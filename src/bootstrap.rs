use std::env;
use std::io::{self, IsTerminal, Write as _};
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use color_eyre::Report;
use color_eyre::Result;
use color_eyre::eyre::Context;

use maki_agent::CancelToken;
use maki_agent::tools::ToolRegistry;
use maki_config::project::{self, ProjectDecision, TrustAnswer, TrustMode, policy_grant};
use maki_config::{
    Config, PermissionsConfig, ProjectConfig, install_model_settings, load_env_files,
    load_permissions,
};
use maki_lua::{
    Declared, DiscoveredPackage, InitFiles, Interaction, PackPlan, PackReport, PluginHost,
};
use maki_providers::Timeouts;
use maki_providers::model::Model;
use maki_providers::provider::BoxFuture;
use maki_server::StackFactory;
use maki_server::services::first_login::FirstLogin;
use maki_server::services::mcp::{McpStartup, SharedMcp};
use maki_storage::StateDir;

use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::provider_scripts;
use crate::setup;

const FALLBACK_MODEL_SPEC: &str = "anthropic/claude-sonnet-4-20250514";
const CONFIG_FALLBACK_WARNING: &str = "config reload failed, using previous config";
const MODEL_FALLBACK_WARNING: &str = "model resolution failed, keeping previous model";
const POLICY_GRANT_NOTICE: &str = "folder trusted by trust.paths pattern";

/// Every way the modes start differently is decided by this alone.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The UI: it can ask, shows startup warnings in its first frame, and
    /// opens on login when no model resolves.
    Tui,
    /// `-p`, with or without the SDK's stream-json input: nothing can answer
    /// a question, warnings go to stderr, and a start without a model is an
    /// error.
    Print,
    /// Starts as `Print` does, but serves the folders an editor opens, which
    /// are usually not the folder ACP was started in.
    Acp,
    /// `Acp` for clients that draw what plugins show. Without a model it starts all the same,
    /// since a client can sign in there.
    #[cfg(unix)]
    Host,
}

impl Mode {
    /// Only the interactive UI can answer an install confirmation or a trust
    /// prompt. The other modes refuse the install with its reason and skip
    /// untrusted project config, terminal or not.
    fn interaction(self) -> Interaction {
        match self {
            Self::Tui => Interaction::Tty,
            #[cfg(unix)]
            Self::Host => Interaction::Clients,
            Self::Print | Self::Acp => Interaction::None,
        }
    }

    /// Whether a warning about the launch folder's trust is about the folder
    /// the run works in.
    fn works_in_launch_folder(self) -> bool {
        matches!(self, Self::Tui | Self::Print)
    }

    /// Whether somebody can sign in once it runs.
    fn takes_a_login(self) -> bool {
        match self {
            Self::Tui => true,
            #[cfg(unix)]
            Self::Host => true,
            Self::Print | Self::Acp => false,
        }
    }

    /// Whether startup catches SIGINT and SIGTERM for the run. `-p` races its
    /// stdin read with the stop, so a signal still ends that read. The UI does
    /// not, so it catches them itself once it has read its prompt.
    fn catches_signals(self) -> bool {
        self != Self::Tui
    }
}

/// `--trust` answers the trust question up front, so it holds wherever Maki
/// runs. Without it the store is the only source of an answer.
pub fn trust_mode(cli: &Cli) -> TrustMode {
    if cli.trust {
        TrustMode::Session
    } else {
        TrustMode::Consult
    }
}

pub fn sanitize_warnings(warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .map(String::as_str)
        .map(maki_lua::sanitize_message)
        .collect()
}

pub fn report_warnings(warnings: impl IntoIterator<Item = String>) {
    for warning in warnings {
        let warning = maki_lua::sanitize_message(&warning);
        // `eprintln!` panics once nobody reads stderr, in the middle of a run.
        let _ = writeln!(io::stderr(), "warning: {warning}");
    }
}

/// One generation of the app: everything torn down and rebuilt on `/reload`.
/// Dropping it joins the Lua thread via `PluginHost::drop`.
pub struct Stack {
    pub plugin_host: PluginHost,
    pub config: Config,
    pub model: Model,
    /// Why [`Self::model`] is only a placeholder: a first build found no model
    /// to start on. The UI opens on login, the sessions of a host say what to do, and a
    /// headless start fails with it.
    pub model_error: Option<Report>,
}

impl Stack {
    pub fn timeouts(&self) -> Timeouts {
        Timeouts::from(&self.config.provider)
    }

    /// What every session a headless mode opens runs on. {stop} ends them
    /// all.
    pub fn session_factory(
        &self,
        launch: &Launch,
        mcp: McpStartup,
        stop: CancelToken,
    ) -> StackFactory {
        StackFactory {
            model: self.model.clone(),
            first_login: self.model_error.is_some().then(|| self.first_login(launch)),
            config: self.config.agent.clone(),
            tool_output_lines: self.config.ui.tool_output_lines,
            timeouts: self.timeouts(),
            defaults: self.config.session_defaults,
            model_policy: Arc::new(self.config.provider.model_policy.clone()),
            plugin_rules: self.plugin_host.plugin_rules(),
            host_prompt: launch.cli.host_prompt(),
            yolo: self.config.permissions.yolo,
            storage: launch.storage.clone(),
            trust_mode: launch.trust_mode,
            trust_policy: Arc::new(self.config.trust.clone()),
            fixed: None,
            mcp: SharedMcp::new(mcp),
            stop,
        }
    }

    /// Looks for a model as this start did.
    fn first_login(&self, launch: &Launch) -> Arc<FirstLogin> {
        let config = Arc::new(self.config.provider.clone());
        let storage = launch.storage.clone();
        let find = move || -> BoxFuture<'static, Option<Model>> {
            let (config, storage) = (Arc::clone(&config), storage.clone());
            Box::pin(async move {
                let found = setup::resolve_model(None, &config, &storage).await;
                found.ok().map(|(model, _)| model)
            })
        };
        Arc::new(FirstLogin::new(&self.model, Box::new(find)))
    }
}

/// Background teardown of the previous generation. `defer` keeps the slow
/// drop (a Lua thread join, capped at 2s in `PluginHost::drop`) off the
/// `/reload` hot path. Joining on replace and on drop covers every exit
/// path, including `?` unwinds, so no VM is abandoned mid-shutdown and at
/// most one teardown is ever in flight.
#[derive(Default)]
pub struct Teardown(Option<JoinHandle<()>>);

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

    /// The tail every mode shares: the plugin host and any teardown still in
    /// flight are joined before the process may exit.
    pub fn finish(mut self, plugin_host: PluginHost) {
        let started = Instant::now();
        drop(plugin_host);
        let stack_ms = started.elapsed().as_millis() as u64;
        self.join();
        tracing::info!(
            stack_ms,
            teardown_ms = started.elapsed().as_millis() as u64 - stack_ms,
            "plugin host and teardown joined"
        );
    }
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.join();
    }
}

/// What every generation is built from, unchanged for the life of the process.
pub struct Launch {
    pub cli: Cli,
    pub cwd: PathBuf,
    pub storage: StateDir,
    pub mode: Mode,
    pub trust_mode: TrustMode,
}

impl Launch {
    pub fn resolve_trust(&self) -> ProjectDecision {
        project::resolve(&self.storage, &self.cwd, self.trust_mode)
    }
}

/// One startup for every mode.
pub struct Bootstrap {
    pub launch: Launch,
    pub trust: ProjectDecision,
    pub stack: Stack,
    pub teardown: Teardown,
    /// For the UI's first frame. A headless start has already printed them.
    pub warnings: Vec<String>,
    /// Names the pattern behind a policy grant in the UI's first frame. A
    /// headless run drops it, since `maki trust list` already shows the grant.
    pub notice: Option<String>,
    /// Set only in the modes where `Mode::catches_signals` holds.
    pub interrupt: Option<Interrupt>,
}

impl Bootstrap {
    pub async fn start(cli: Cli, mode: Mode) -> Result<Self> {
        let storage = setup::state_dir()?;
        maki_providers::model_registry::load(&storage);

        let launch = Launch {
            cwd: env::current_dir().unwrap_or_else(|_| ".".into()),
            trust_mode: trust_mode(&cli),
            cli,
            storage,
            mode,
        };
        // Trust comes first, because it decides whether the project `.env`
        // may load at all.
        let mut trust = launch.resolve_trust();
        load_env_files(&trust.project_config);
        let mut teardown = Teardown::default();
        let (mut stack, mut warnings) = build_stack(&launch, &trust, None).await?;

        // The card owns the terminal, so it is drawn before logging, telemetry
        // and the panic hook claim it, and while the process is still
        // single-threaded. Every mode settles the question here, so a policy
        // grant reaches `-p`, the SDK and ACP exactly as it reaches the UI.
        // Only the card is TUI-only.
        let can_ask = mode == Mode::Tui && io::stdin().is_terminal() && io::stderr().is_terminal();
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
                trust = project::apply_answer(&launch.storage, trust, answer);
                if should_load_project_env(was_trusted, trust.project_config.is_trusted()) {
                    // The trust in force changed, so the stack is built again
                    // on the project's config and `.env`. The untrusted
                    // build's warnings describe a config this run no longer
                    // uses, and `build_stack` reports `trust.warning` itself.
                    (stack, warnings, _) = rebuild(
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
                    warnings.extend(trust.warning.clone());
                }
            }
            // A run that cannot ask says so instead of silently dropping the files.
            None if mode.works_in_launch_folder() => {
                warnings.extend(trust.state.restricted_warning());
            }
            None => {}
        }

        setup::init_reports(
            &stack.config.storage,
            &stack.config.telemetry,
            trust.project_config.config_root(),
        );
        setup::warn_ignored_provider_fields();

        if mode != Mode::Tui {
            // Plugin discovery ran before logging existed, so its problems
            // reached no log either. The UI shows them in its first frame. A
            // mode without the UI reports them here, or a broken package
            // fails in complete silence.
            warnings.extend(stack.config.permissions.faults.iter().cloned());
            warnings.extend(provider_scripts::startup_warning());
            report_warnings(mem::take(&mut warnings));
            // After the warnings, which may say why: a provider package that
            // failed to load, say.
            match stack.model_error.take() {
                Some(error) if mode.takes_a_login() => {
                    report_warnings([format!("{error:#}")]);
                    stack.model_error = Some(error);
                }
                Some(error) => return Err(error),
                None => {}
            }
        }

        Ok(Self {
            launch,
            trust,
            stack,
            teardown,
            warnings,
            notice,
            // After logging, so a signal that cannot be caught is logged.
            interrupt: mode.catches_signals().then(Interrupt::install),
        })
    }

    /// Fires on the first SIGINT or SIGTERM, in the modes that catch them.
    pub fn stop(&self) -> CancelToken {
        self.interrupt
            .as_ref()
            .map_or_else(CancelToken::none, Interrupt::stop)
    }

    /// The end of every mode without the UI, once its sessions ended. The plugin host goes, and
    /// a caught signal then exits as the signal would have.
    pub async fn finish(self) {
        self.teardown.finish(self.stack.plugin_host);
        if let Some(interrupt) = self.interrupt {
            interrupt.exit_if_caught().await;
        }
    }
}

/// Everything a non-session subcommand needs before it can do work: the model
/// registry, project trust, `.env`, the plugin host, the effective config, and
/// logging and telemetry, so a plugin's `maki.log.*` has somewhere to go. One
/// function, so the next subcommand cannot forget a step.
pub async fn subcommand_stack(
    no_plugins: bool,
    no_jit: bool,
    trust_mode: TrustMode,
) -> Result<(PluginHost, Config)> {
    // First, as in `Bootstrap::start`, so anything that resolves a model sees
    // the models a session would.
    let storage = setup::state_dir()?;
    maki_providers::model_registry::load(&storage);
    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    // The `trust.paths` policy deliberately stops at the session entry points
    // (`Bootstrap::start`, `maki-acp`): a one-shot utility would record a grant
    // the user never saw, for a session it never runs.
    let trust = project::resolve_noninteractive(&cwd, trust_mode);
    load_env_files(&trust.project_config);

    let mut host = PluginHost::start(
        Arc::clone(ToolRegistry::global_arc()),
        Interaction::None,
        !no_jit,
    )
    .context("initialize lua plugin host")?;
    let (config, warnings) = load_plugins(
        &mut host,
        no_plugins,
        BuiltinFailure::Fatal,
        Interaction::None,
        |host, names, warnings| {
            // `notices`, not `warning`: these commands never ask, so the
            // skipped path and how to undo it are the only sign the project
            // config did nothing.
            warnings.extend(trust.notices());
            let raw = host
                .load_init_files(
                    InitFiles::resolve(&trust.project_config, no_plugins),
                    warnings,
                )
                .context("load init.lua files")?;
            let mut config = raw
                .unwrap_or_default()
                .into_config(&names(host)?)
                .context("invalid config")?;
            config.permissions = load_permissions(&trust.project_config);
            warnings.extend(config.permissions.faults.iter().cloned());
            config.validate()?;
            install_model_settings(
                config.context_window,
                config.provider.model_defaults.clone(),
            );
            Ok(config)
        },
    )
    .await?;
    // Plugins load before logging, as in `Bootstrap::start`, because the
    // config that sets logging up comes from Lua.
    setup::init_reports(
        &config.storage,
        &config.telemetry,
        trust.project_config.config_root(),
    );
    report_warnings(warnings);
    Ok((host, config))
}

/// What a builtin that fails to load means for the run in progress.
#[derive(Clone, Copy)]
enum BuiltinFailure {
    /// Startup has nothing to fall back on.
    Fatal,
    /// `/reload` keeps the open UI alive, so the failure is only reported.
    Warn,
}

/// Discovered package names plus the ones `init.lua` declared with
/// `maki.pack.add`. Resolved by `build_config` instead of handed to it, because
/// the declared set is only complete once the init files have run, and
/// validation would otherwise reject a `plugins.<name>` for a package the user
/// just declared.
type KnownNames<'a> = dyn Fn(&PluginHost) -> Result<Vec<String>> + 'a;

/// The plugin startup every entry point shares. Packages are discovered before
/// `build_config` runs, so `plugins.<name>` can configure an installed package,
/// declared ones are installed after it, and everything is loaded after the
/// builtins, so a package claiming a builtin tool name is the side that fails.
///
/// `interaction` decides whether an install that needs the user's confirmation
/// may ask for it or has to fail. Only the interactive UI can answer.
///
/// Warnings are returned sanitized and the caller picks where they go. The
/// extra `Vec` handed to `build_config` is for warnings raised while building it.
async fn load_plugins(
    host: &mut PluginHost,
    no_plugins: bool,
    on_builtin_failure: BuiltinFailure,
    interaction: Interaction,
    build_config: impl FnOnce(&PluginHost, &KnownNames<'_>, &mut Vec<String>) -> Result<Config>,
) -> Result<(Config, Vec<String>)> {
    // Opens the provider registration window and drops what the previous load
    // registered: on a `/reload` this host is a new one, and an entry the old
    // one left behind answers on a channel nobody serves.
    maki_providers::plugin::begin_load();
    let legacy_warnings = maki_providers::plugin::keep_legacy_selections();

    let discovery = maki_lua::discover_installed(no_plugins);
    // Includes the names discovery refused, so a package it could not read does
    // not become a config error pointing at the user's `plugins.<name>` table.
    let discovered_names = discovery.known_names();
    let mut warnings: Vec<String> = discovery
        .problems
        .into_iter()
        .map(|problem| format!("skipping package: {problem}"))
        .collect();
    warnings.extend(legacy_warnings);

    let config = build_config(
        host,
        &|host: &PluginHost| {
            let mut names = discovered_names.clone();
            names.extend(declared_packages(host)?.into_iter().map(|d| d.spec.name));
            names.sort();
            names.dedup();
            Ok(names)
        },
        &mut warnings,
    )?;

    // Before any plugin can call `maki.net`, so the first request already sees
    // the hosts the user exempted from the private-address block.
    maki_lua::set_allowed_private_hosts(&config.net.allowed_private_hosts);
    maki_lua::set_shell_preference(config.agent.shell.clone());

    if let Err(e) = host.load_builtins(&config.plugins) {
        let e = Report::from(e).wrap_err("load builtin plugins");
        match on_builtin_failure {
            BuiltinFailure::Fatal => return Err(e),
            BuiltinFailure::Warn => warnings.push(format!("{e:#}")),
        }
    }

    // Installing here rather than inside `maki.pack.add` keeps a clone off the
    // Lua thread, and is the phase Neovim's own `load` default defers to.
    let declared = declared_packages(host)?;
    let installed = maki_lua::install_declared(&declared, interaction).await;
    warnings.extend(installed.failures);
    let available: Vec<DiscoveredPackage> = discovery
        .packages
        .into_iter()
        .chain(installed.packages)
        .collect();
    warnings.extend(host.load_declared_packages(&available, &declared, &config.plugins));

    // Last, so it covers every load above. Taking empties it, so a later
    // `/reload` only reports what that load found.
    warnings.extend(host.take_key_warning());

    // Publishes this load's providers in one step. Until here every reader
    // still sees the generation that was serving, so a `/reload` never opens a
    // window in which a registered provider answers "unknown".
    maki_providers::plugin::commit_load();

    Ok((config, sanitize_warnings(&warnings)))
}

fn declared_packages(host: &PluginHost) -> Result<Vec<Declared>> {
    host.declared_packages().context("read declared packages")
}

/// Without its permissions, see [`with_permissions`].
fn load_config(
    plugin_host: &PluginHost,
    cli: &Cli,
    init_files: InitFiles,
    names: &KnownNames<'_>,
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

/// The one construction path for a generation. First startup passes
/// `fallback: None` and fails fast. `/reload` passes the last-good config and
/// model, so a broken config reopens the UI with a warning instead of exiting.
async fn build_stack(
    launch: &Launch,
    trust: &ProjectDecision,
    fallback: Option<(Config, Model)>,
) -> Result<(Stack, Vec<String>)> {
    let cli = &launch.cli;
    let interaction = launch.mode.interaction();
    let mut plugin_host = PluginHost::start(
        Arc::clone(ToolRegistry::global_arc()),
        interaction,
        !cli.no_jit,
    )
    .context("initialize lua plugin host")?;

    let (fallback_config, fallback_model) = fallback.unzip();
    let last_permissions = fallback_config
        .as_ref()
        .map(|config| config.permissions.clone());
    let (mut config, mut warnings) = load_plugins(
        &mut plugin_host,
        cli.no_plugins,
        if fallback_model.is_some() {
            BuiltinFailure::Warn
        } else {
            BuiltinFailure::Fatal
        },
        interaction,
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

    setup::remember_thinking(&mut config.session_defaults, &launch.storage);
    let model_result =
        setup::resolve_model(cli.model.as_deref(), &config.provider, &launch.storage).await;
    // A missing model is only judged once trust settles: the trusted rebuild
    // can bring the provider or the key the untrusted one lacked.
    let (model, model_error) = match (model_result, fallback_model) {
        (Ok((m, warning)), _) => {
            warnings.extend(warning);
            (m, None)
        }
        (Err(e), Some(last_model)) => {
            warnings.push(format!("{MODEL_FALLBACK_WARNING}: {e:#}"));
            (last_model, None)
        }
        (Err(e), None) => {
            let placeholder = Model::from_spec(FALLBACK_MODEL_SPEC).expect("fallback model");
            (placeholder, Some(e))
        }
    };

    Ok((
        Stack {
            plugin_host,
            config,
            model,
            model_error,
        },
        sanitize_warnings(&warnings),
    ))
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
pub async fn rebuild(
    launch: &Launch,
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
    // env load may not run beside a thread that can read the env. An ordinary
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::panic;
    use std::sync::atomic::{AtomicBool, Ordering};

    use clap::Parser;
    use color_eyre::eyre::eyre;
    use maki_config::{DefaultEffect, Effect, PROJECT_DIR, RawConfig};
    use maki_providers::test_support::isolated_home;
    use maki_storage::paths;
    use tempfile::tempdir;
    use test_case::test_case;

    use super::*;

    const LOAD_ERROR: &str = "boom";
    const BROKEN_INIT_LUA: &str = "error('broken init.lua must not run')";
    const PERMISSIONS_FILE: &str = "permissions.toml";

    fn no_names(_: &PluginHost) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn test_config() -> Config {
        RawConfig::default()
            .into_config(&[])
            .expect("default config")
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
    fn teardown_keeps_working_after_a_panic() {
        let prev_hook = panic::take_hook();
        panic::set_hook(Box::new(|_| {}));

        let after_panic_ran = Arc::new(AtomicBool::new(false));
        let mut teardown = Teardown::default();
        teardown.defer(|| panic!("intentional"));
        let set = Arc::clone(&after_panic_ran);
        teardown.defer(move || set.store(true, Ordering::Release));
        drop(teardown);

        panic::set_hook(prev_hook);
        assert!(after_panic_ran.load(Ordering::Acquire));
    }

    #[test]
    fn broken_config_with_fallback_uses_last_good_and_warns() {
        let mut last_good = test_config();
        last_good.session_defaults.fast = true;
        let mut warnings = Vec::new();

        let (config, fell_back) =
            config_or_fallback(Err(eyre!(LOAD_ERROR)), Some(last_good), &mut warnings)
                .expect("fallback config");

        assert!(fell_back);
        assert!(config.session_defaults.fast);
        assert_eq!(
            warnings,
            [format!("{CONFIG_FALLBACK_WARNING}: {LOAD_ERROR}")]
        );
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
        let file = maki_dir.join(PERMISSIONS_FILE);
        fs::write(&file, "[bash]\nallow = [\"git *\"]\ndeny = [\"mv *\"]\n").expect("write old");
        let project = project::resolve_noninteractive(dir.path(), TrustMode::Session);
        let last_good = load_permissions(&project.project_config);
        assert_eq!(last_good.rules.len(), 2);
        fs::write(&file, content).expect("write permissions");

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
        let home = isolated_home();
        let global = paths::config_dir().expect("config dir");
        let maki_dir = home.path().join("repo").join(PROJECT_DIR);
        for (dir, content) in [(&global, "default = \"allow\"\n"), (&maki_dir, "[bash\n")] {
            fs::create_dir_all(dir).expect("mkdir");
            fs::write(dir.join(PERMISSIONS_FILE), content).expect("write permissions");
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

        let error = config_or_fallback(Err(eyre!(LOAD_ERROR)), None, &mut warnings)
            .err()
            .expect("no fallback to use");

        assert_eq!(error.to_string(), LOAD_ERROR);
        assert!(warnings.is_empty());
    }

    /// `--no-plugins` resolves to `InitFiles::Disabled`, which must keep a
    /// broken `init.lua` from running. The enabled case proves the file would
    /// have failed the load.
    #[test_case(true ; "disabled_init_files_skip_a_broken_init_lua")]
    #[test_case(false ; "a_broken_project_init_lua_fails_the_load")]
    fn broken_init_lua(disabled: bool) {
        let dir = tempdir().expect("tempdir");
        let maki_dir = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).expect("mkdir .maki");
        let init_lua = maki_dir.join("init.lua");
        fs::write(&init_lua, BROKEN_INIT_LUA).expect("write init.lua");
        let init_files = if disabled {
            InitFiles::Disabled
        } else {
            InitFiles::GlobalAndProject(init_lua)
        };
        let mut plugin_host = PluginHost::new(Arc::new(ToolRegistry::new())).expect("plugin host");

        let loaded = load_config(
            &plugin_host,
            &Cli::parse_from(["maki"]),
            init_files,
            &no_names,
            &mut Vec::new(),
        );

        assert_eq!(loaded.is_ok(), disabled);
        plugin_host.begin_shutdown();
    }
}
