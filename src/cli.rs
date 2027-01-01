use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum, value_parser};
use color_eyre::Result;
use color_eyre::eyre::bail;
use thiserror::Error;

use maki_agent::HostPrompt;
use maki_agent::tools::{all_builtin_tool_names, is_builtin_tool};
use maki_config::AgentConfig;
use maki_storage::eprintln;

use crate::print::OutputFormat;
use crate::remote::{Machine, Target};

const DEFAULT_BACKGROUND_TIMEOUT_SECS: u64 = 600;
/// A week. The deadline is an `Instant`, which panics on overflow.
const MAX_BACKGROUND_TIMEOUT_SECS: u64 = 7 * 24 * 60 * 60;
const HOST_PROMPT_PATHS: &[RunPath] = &[
    RunPath::Tui,
    RunPath::Print,
    RunPath::Sdk,
    RunPath::Acp,
    RunPath::SystemPromptPreview,
];
/// Of `maki serve --listen` and of a client that names none.
pub const LISTEN_PORT: u16 = 7777;
const NOT_AN_ADDRESS: &str =
    "write an IP address of this machine, like 100.64.0.5 or 100.64.0.5:7777";
/// Stands for the host of a target nobody named.
const ANY_HOST: &str = "HOST";

/// Where a run goes, for flags only some paths read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RunPath {
    Tui,
    Print,
    Sdk,
    Acp,
    SystemPromptPreview,
    Other,
}

impl fmt::Display for RunPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tui => "the TUI",
            Self::Print => "--print",
            Self::Sdk => "SDK mode (--print --input-format stream-json)",
            Self::Acp => "maki acp",
            Self::SystemPromptPreview => "maki prompt system (without --tools)",
            Self::Other => "this subcommand",
        })
    }
}

struct ScopedFlag {
    name: &'static str,
    set: bool,
    paths: &'static [RunPath],
}

#[derive(Debug, Error)]
#[error("--{flag} does not work with {path}. It applies to: {supported}")]
pub struct UnsupportedFlag {
    flag: &'static str,
    path: RunPath,
    supported: String,
}

#[derive(Clone, ValueEnum, Default)]
pub enum PromptVariant {
    #[default]
    System,
    Research,
    General,
}

#[derive(Clone, ValueEnum, Default)]
pub enum InputFormat {
    #[default]
    Text,
    StreamJson,
}

#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsagePeriod {
    #[default]
    Month,
    Day,
    Week,
    Year,
}

#[derive(Parser)]
#[command(name = "maki", version, about = "AI coding agent for the terminal")]
// Only one way to name the session to load, or the resolver would quietly pick
// one. `--fork-session` requires it, since forking nothing used to start a
// blank session.
#[command(group = ArgGroup::new("loaded").args(["continue_session", "resume"]))]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Non-interactive mode. Runs the prompt and exits. Compatible with Claude Code's --print flag
    #[arg(short, long)]
    pub print: bool,

    /// Attach an image to the prompt in --print mode as vision content (repeatable)
    #[arg(long = "image", value_name = "PATH")]
    pub images: Vec<PathBuf>,

    /// Model spec (provider/model-id). Defaults to last used model, then configured default_model, then auto-detected
    #[arg(short, long)]
    pub model: Option<String>,

    /// Include full turn-by-turn messages in --print output
    #[arg(long)]
    pub verbose: bool,

    /// Go on with the session you opened last in this directory
    #[arg(short = 'c', long = "continue")]
    pub continue_session: bool,

    /// Resume a specific session by its ID, or open the session picker when no ID is given
    #[arg(
        short = 'r',
        long,
        visible_short_alias = 's',
        visible_alias = "session"
    )]
    pub resume: Option<Option<String>>,

    /// Output format for --print mode
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub output_format: OutputFormat,

    /// Input format (text or stream-json for SDK mode)
    #[arg(long, value_enum, default_value_t = InputFormat::Text)]
    pub input_format: InputFormat,

    /// Skip loading custom commands from .maki/commands, .claude/commands, etc.
    #[arg(long)]
    pub no_commands: bool,

    /// Skip user `init.lua` files (global and project) but keep the Lua
    /// host and every builtin plugin running, so tools and the default
    /// keymap still load. Use this to recover from a broken `init.lua`
    /// or keymap override. Only Lua `init.lua` files are affected;
    /// `permissions.toml`, custom commands, and env files load as usual.
    #[arg(long)]
    pub no_plugins: bool,

    /// Run plugin Lua on the interpreter with full debug info (no native codegen)
    #[arg(long)]
    pub no_jit: bool,

    /// Skip all permission prompts (allow everything)
    #[arg(long, alias = "dangerously-skip-permissions")]
    pub yolo: bool,

    /// Load shared project `.maki` config for this run without asking and
    /// without recording an answer. For containers and CI, where the state
    /// directory is thrown away anyway. Only use it on a project you trust.
    #[arg(long)]
    pub trust: bool,

    /// Exit after the agent completes (for automation workflows)
    #[arg(long)]
    pub exit_on_done: bool,

    /// Pre-approve tools (comma-separated). Accepts PascalCase (Claude Code) or snake_case.
    #[arg(long, value_delimiter = ',', visible_alias = "allowedTools")]
    pub allowed_tools: Vec<String>,

    /// Disallowed tools (comma-separated).
    #[arg(long, value_delimiter = ',', visible_alias = "disallowedTools")]
    pub disallowed_tools: Vec<String>,

    /// Write this run under a chosen session ID, unless one already exists there
    #[arg(long)]
    pub session_id: Option<String>,

    /// Fork the loaded session under a new ID
    #[arg(long, requires = "loaded")]
    pub fork_session: bool,

    /// Maximum number of agent turns
    #[arg(long)]
    pub max_turns: Option<u32>,

    /// Stop once the session has spent this many USD
    #[arg(long, value_name = "USD", value_parser = parse_budget_usd)]
    pub max_budget_usd: Option<f64>,

    /// Replace the main agent's system prompt
    #[arg(long)]
    pub system_prompt: Option<String>,

    /// Append text to the main agent's system prompt
    #[arg(long)]
    pub append_system_prompt: Option<String>,

    /// Permission mode for SDK
    #[arg(long)]
    pub permission_mode: Option<String>,

    /// Include partial streaming messages in SDK output
    #[arg(long)]
    pub include_partial_messages: bool,

    /// Open the TUI on a session that runs in the background: `host[:folder]`
    /// over ssh, `docker://name[/folder]` or `podman://` in a container,
    /// `maki://host[:port][/folder]` where `maki serve --listen` runs, or
    /// `local[:folder]` on this machine. Without a target it is the last one,
    /// and a prompt goes ahead of the flag. The session goes on there if the
    /// link drops or maki quits. This is a preview. A script runs
    /// `ssh host maki -p` instead
    #[arg(long, value_name = "TARGET")]
    pub remote: Option<Option<Target>>,

    /// How long --print, SDK mode and --exit-on-done stay up for background
    /// tasks once their input ends. Each result that comes back in time wakes
    /// the model for another turn. Tasks still running after this are stopped.
    /// Unset: --print and SDK mode run with background tasks off, so every
    /// tool call blocks until it finishes and a result means the work is
    /// done, while --exit-on-done waits 600. 0 turns them off for ACP as
    /// well. At most a week
    #[arg(
        long,
        value_name = "SECS",
        value_parser = value_parser!(u64).range(..=MAX_BACKGROUND_TIMEOUT_SECS),
    )]
    pub background_timeout: Option<u64>,

    /// Permission prompt tool (accepted for compat, used in SDK mode)
    #[arg(long, hide = true)]
    pub permission_prompt_tool: Option<String>,

    // Accepted but ignored, so Claude Code SDK callers don't break.
    #[arg(long, hide = true)]
    pub fallback_model: Option<String>,
    #[arg(long, hide = true)]
    pub settings: Option<String>,
    #[arg(long, hide = true)]
    pub setting_sources: Option<String>,
    #[arg(long, hide = true)]
    pub add_dir: Option<String>,
    #[arg(long, hide = true)]
    pub strict_mcp_config: bool,
    #[arg(long, hide = true)]
    pub include_hook_events: bool,
    #[arg(long, hide = true)]
    pub mcp_config: Option<String>,
    #[arg(long, hide = true)]
    pub tools: Option<String>,
    #[arg(long, hide = true)]
    pub betas: Option<String>,
    #[arg(long, hide = true)]
    pub max_thinking_tokens: Option<String>,
    #[arg(long, hide = true)]
    pub effort: Option<String>,
    #[arg(long, hide = true)]
    pub json_schema: Option<String>,
    #[arg(long, hide = true)]
    pub thinking: Option<String>,
    #[arg(long, hide = true)]
    pub thinking_display: Option<String>,

    /// Initial prompt (reads stdin if piped)
    #[arg(value_name = "PROMPT")]
    pub initial_prompt: Option<String>,
}

fn parse_budget_usd(value: &str) -> Result<f64> {
    match value.parse::<f64>() {
        Ok(limit) if limit.is_finite() && limit > 0.0 => Ok(limit),
        _ => bail!("`{value}` is not a positive dollar amount"),
    }
}

impl Cli {
    pub fn warn_ignored_flags(&self) {
        let ignored = [
            ("fallback-model", self.fallback_model.is_some()),
            ("settings", self.settings.is_some()),
            ("setting-sources", self.setting_sources.is_some()),
            ("add-dir", self.add_dir.is_some()),
            ("strict-mcp-config", self.strict_mcp_config),
            ("include-hook-events", self.include_hook_events),
            ("mcp-config", self.mcp_config.is_some()),
            ("tools", self.tools.is_some()),
            ("betas", self.betas.is_some()),
            ("max-thinking-tokens", self.max_thinking_tokens.is_some()),
            ("effort", self.effort.is_some()),
            ("json-schema", self.json_schema.is_some()),
            ("thinking", self.thinking.is_some()),
            ("thinking-display", self.thinking_display.is_some()),
        ];
        for (flag, set) in &ignored {
            if *set {
                eprintln!("warning: --{flag} is accepted but ignored");
            }
        }
    }

    /// `--allowed-tools` replaces the allowlist and rejects an unknown name;
    /// `--disallowed-tools` adds to the denylist and skips one.
    pub fn apply_tool_flags(&self, agent: &mut AgentConfig) -> Result<()> {
        if !self.allowed_tools.is_empty() {
            agent.allowed_tools = self
                .allowed_tools
                .iter()
                .map(|t| normalize_tool_name(t))
                .collect::<Result<Vec<_>>>()?;
        }
        agent.disabled_tools.extend(
            self.disallowed_tools
                .iter()
                .filter_map(|t| normalize_tool_name(t).ok()),
        );
        Ok(())
    }

    pub fn is_sdk_mode(&self) -> bool {
        self.print && matches!(self.input_format, InputFormat::StreamJson)
    }

    pub fn host_prompt(&self) -> HostPrompt {
        HostPrompt::new(
            self.system_prompt.as_deref(),
            self.append_system_prompt.as_deref(),
        )
    }

    fn run_path(&self) -> RunPath {
        match self.command {
            Some(Command::Acp { .. }) => RunPath::Acp,
            Some(Command::Prompt(PromptArgs {
                variant: PromptVariant::System,
                tools: false,
                ..
            })) => RunPath::SystemPromptPreview,
            Some(_) => RunPath::Other,
            None if self.is_sdk_mode() => RunPath::Sdk,
            None if self.print => RunPath::Print,
            None => RunPath::Tui,
        }
    }

    /// The one list of which run paths read which flag. Only flags whose
    /// silent drop changes what the agent does are here. Output flags like
    /// `--verbose` stay out, because Claude Code wrappers pass them on every
    /// path. `every_visible_flag_is_placed` makes each new flag pick a side,
    /// and the matrix in `site/docs/content/cli/_index.md` is a copy by hand.
    fn scoped_flags(&self) -> [ScopedFlag; 7] {
        let host_prompt = self.host_prompt();
        [
            ScopedFlag {
                name: "remote",
                set: self.remote.is_some(),
                paths: &[RunPath::Tui],
            },
            ScopedFlag {
                name: "system-prompt",
                set: host_prompt.replaces(),
                paths: HOST_PROMPT_PATHS,
            },
            ScopedFlag {
                name: "append-system-prompt",
                set: host_prompt.appends(),
                paths: HOST_PROMPT_PATHS,
            },
            ScopedFlag {
                name: "max-turns",
                set: self.max_turns.is_some(),
                paths: &[RunPath::Print, RunPath::Sdk],
            },
            ScopedFlag {
                name: "max-budget-usd",
                set: self.max_budget_usd.is_some(),
                paths: &[RunPath::Print, RunPath::Sdk],
            },
            ScopedFlag {
                name: "permission-mode",
                set: self.permission_mode.is_some(),
                paths: &[RunPath::Sdk],
            },
            ScopedFlag {
                name: "image",
                set: !self.images.is_empty(),
                paths: &[RunPath::Print],
            },
        ]
    }

    /// Runs before anything else, so a run path can read these flags as they
    /// are without checking again which path it is on.
    pub fn check_run_path_flags(&self) -> Result<(), UnsupportedFlag> {
        let path = self.run_path();
        let Some(flag) = self
            .scoped_flags()
            .into_iter()
            .find(|flag| flag.set && !flag.paths.contains(&path))
        else {
            return Ok(());
        };
        Err(UnsupportedFlag {
            flag: flag.name,
            path,
            supported: flag
                .paths
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        })
    }

    /// `--remote` opens the TUI alone. A session of a host runs on the
    /// host's own config, so a flag that would not reach it is refused rather
    /// than dropped. Runs ahead of [`Self::check_run_path_flags`], which
    /// cannot tell a script what to run instead.
    pub fn check_remote_flags(&self) -> Result<()> {
        if let Some(target) = self.remote.as_ref().filter(|_| self.print) {
            let any = || Target {
                machine: Machine::Ssh(ANY_HOST.into()),
                folder: None,
            };
            let instead = target.clone().unwrap_or_else(any).script_command();
            bail!(
                "--remote only opens the TUI. A script runs maki on the host: `{instead}`, with its input on stdin"
            );
        }
        let attached = matches!(self.command, Some(Command::Acp { attach: true, .. }));
        if self.remote.is_none() && !attached {
            return Ok(());
        }
        let host_prompt = self.host_prompt();
        let local = [
            ("system-prompt", host_prompt.replaces()),
            ("append-system-prompt", host_prompt.appends()),
            ("allowed-tools", !self.allowed_tools.is_empty()),
            ("disallowed-tools", !self.disallowed_tools.is_empty()),
            ("no-commands", self.no_commands),
            ("trust", self.trust),
            ("no-plugins", self.no_plugins),
            // An editor picks its sessions itself.
            ("session-id", self.session_id.is_some() && attached),
            ("fork-session", self.fork_session && attached),
            ("exit-on-done", self.exit_on_done),
            // An editor's sessions do get it.
            (
                "background-timeout",
                self.background_timeout.is_some() && !attached,
            ),
        ];
        match local.into_iter().find(|(_, set)| *set) {
            Some((flag, _)) => bail!("--{flag} does not reach a session that runs in a host"),
            None => Ok(()),
        }
    }

    /// `None` when background tasks are off. `-p` promises one answer. An SDK
    /// client reads each result as finished work, and no turn wakes while its
    /// stdin is open, so a turn that ends with tasks still out looks done
    /// when it is not. Both only wait when asked to.
    pub fn background_wait(&self) -> Option<Duration> {
        let secs = self.background_timeout.unwrap_or(if self.print {
            0
        } else {
            DEFAULT_BACKGROUND_TIMEOUT_SECS
        });
        (secs > 0).then(|| Duration::from_secs(secs))
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Manage API authentication
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// List all available models
    Models {
        /// Refetch the models.dev catalog, ignoring its 24h cache
        #[arg(long)]
        refresh: bool,
    },
    /// Manage sessions
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Token usage per model and provider by day, week, month or year
    Usage {
        /// Bucket size: day, week, month (default) or year
        #[arg(long, value_enum, default_value_t = UsagePeriod::Month)]
        by: UsagePeriod,
        /// Include sessions from all projects, not just the current one
        #[arg(short, long)]
        global: bool,
        /// Only this project directory (default: the current one)
        #[arg(long, value_name = "CWD", conflicts_with = "global")]
        project: Option<String>,
        /// Only models whose spec contains this substring
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Only models from this provider (the part before the first '/')
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Only rounds billed on or after this date (YYYY, YYYY-MM or YYYY-MM-DD)
        #[arg(long, value_name = "DATE")]
        since: Option<String>,
        /// Only rounds billed before this date (YYYY, YYYY-MM or YYYY-MM-DD)
        #[arg(long, value_name = "DATE")]
        before: Option<String>,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Run the index tool on a file to see how it looks like
    Index { path: String },
    /// Manage MCP server authentication
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Update maki to the latest version
    Update {
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
        /// Disable syntax highlighting
        #[arg(long)]
        no_color: bool,
    },
    /// Rollback to the previous version
    Rollback,
    /// Run as an ACP (Agent Client Protocol) server over stdio
    Acp {
        /// Model spec (provider/model-id)
        #[arg(short, long)]
        model: Option<String>,
        /// Skip all permission prompts
        #[arg(long)]
        yolo: bool,
        /// Run each session in the background host of its folder, on that
        /// folder's config, so it outlives the editor
        #[arg(long, conflicts_with_all = ["model", "yolo"])]
        attach: bool,
    },
    /// Carry the session api between stdio and the host of a folder, starting it if need
    /// be. `--remote` runs this over ssh
    #[cfg(unix)]
    #[command(hide = true)]
    Attach {
        #[arg(long, required = true)]
        stdio: bool,
        /// Start nothing and exit with a code of its own while nobody said whether to
        /// trust the folder. Only a client whose user can answer sets it
        #[arg(long)]
        ask: bool,
        /// The client was here before, so leave a host of another wire alone
        #[arg(long)]
        redial: bool,
        #[arg(last = true, required = true)]
        folder: PathBuf,
    },
    /// Run the sessions of one folder until nobody needs them. Clients start it
    #[cfg(unix)]
    #[command(hide = true)]
    Host {
        #[arg(long, value_name = "PATH")]
        socket: PathBuf,
        #[arg(last = true, required = true)]
        folder: PathBuf,
    },
    /// See and stop the background hosts that keep sessions running, one per folder.
    /// `--remote` and `maki acp --attach` start them
    #[command(arg_required_else_help = true, args_conflicts_with_subcommands = true)]
    Serve {
        /// Let other machines reach the hosts here on a port, with `maki --remote maki://ADDR`.
        /// It takes one address of this machine, or 0.0.0.0 for every network. Who has the
        /// secret can run commands as you. This is a preview
        #[arg(long, value_name = "ADDR[:PORT]", value_parser = listen_address)]
        listen: Option<Option<SocketAddr>>,
        #[command(subcommand)]
        action: Option<ServeAction>,
    },
    /// Show the rendered system prompt or tool definitions
    Prompt(PromptArgs),
    /// Data migration utilities
    Migrate {
        #[command(subcommand)]
        action: MigrateAction,
    },
    /// Manage projects that may load automatic shared project configuration
    Trust {
        #[command(subcommand)]
        action: TrustAction,
    },
}

#[derive(Args)]
pub struct PromptArgs {
    /// Prompt variant: system (default), research, general
    #[arg(value_enum, default_value_t = PromptVariant::System)]
    pub variant: PromptVariant,
    /// Append the plan mode reminder to the system prompt
    #[arg(long)]
    pub plan: bool,
    /// Show tool definitions (JSON) instead of prompt text
    #[arg(long)]
    pub tools: bool,
    /// With --tools: show only tool names, one per line
    #[arg(long, requires = "tools")]
    pub names: bool,
}

#[derive(Subcommand)]
pub enum ServeAction {
    /// List the hosts that run, and whether they work
    Status,
    /// Stop the host of a folder, or all of them. Sessions are saved, and a run is cut off.
    /// A client that is still attached starts its host again
    Stop {
        /// The folder whose host to stop
        #[arg(value_name = "DIR")]
        folder: Option<PathBuf>,
    },
    /// Show the secret that lets other machines in. Whoever has it can run commands as you
    Secret {
        /// Make a new one. The old one lets nobody in any more, and who came in with it is out
        #[arg(long)]
        new: bool,
    },
}

#[derive(Subcommand)]
pub enum TrustAction {
    /// Trust a project to load automatic shared .maki configuration
    Add {
        /// Project to trust. Defaults to the current directory
        path: Option<PathBuf>,
        /// Skip the confirmation prompt
        #[arg(long)]
        yes: bool,
    },
    /// Remove a stored project trust decision
    Remove {
        /// Project to remove. Defaults to the current directory
        path: Option<PathBuf>,
    },
    /// List stored project trust decisions
    List,
    /// Ask whether to trust a project that waits for an answer, as a start in it does.
    /// `--remote` runs it over ssh
    #[cfg(unix)]
    #[command(hide = true)]
    Ask { path: PathBuf },
}

#[derive(Subcommand)]
pub enum SessionAction {
    /// List sessions
    List {
        /// Show sessions from all projects
        #[arg(short, long)]
        global: bool,
        /// Print machine-readable session summaries, one JSON array
        #[arg(long)]
        json: bool,
    },
    /// Delete a session
    Delete {
        /// Session ID (see `maki session list`)
        #[arg(value_name = "SESSION_ID")]
        session_id: String,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        force: bool,
    },
    /// Write a session as a portable JSON transcript to stdout
    Export {
        /// Session ID (see `maki session list`)
        #[arg(value_name = "SESSION_ID")]
        session_id: String,
    },
    /// Store a JSON transcript as a new session in this directory and print its ID
    Import {
        /// Transcript file, or stdin when omitted or `-`
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum MigrateAction {
    /// Move ~/.maki/ to the XDG directories (maki also does this on startup)
    Xdg,
    /// Print a prompt that ports your old provider scripts to Lua plugins
    Providers,
}

#[derive(Subcommand)]
pub enum McpAction {
    /// Authenticate with an MCP server
    Auth {
        /// Server name from config
        server: String,
    },
    /// Remove stored OAuth credentials for an MCP server
    Logout {
        /// Server name from config
        server: String,
    },
}

#[derive(Subcommand)]
pub enum AuthAction {
    /// Authenticate with a provider (interactive if no provider specified)
    Login {
        /// Provider slug (e.g. zai, openai, xai). Omit for interactive selection.
        provider: Option<String>,
    },
    /// Remove stored credentials for a provider
    Logout {
        /// Provider slug (e.g. openai, xai)
        provider: String,
    },
    /// Show authentication status for all providers
    Status,
}

/// No names, since one can stand for another address than its owner thinks. Debian has its own
/// name at 127.0.1.1.
fn listen_address(text: &str) -> Result<SocketAddr, String> {
    let ip = text
        .parse()
        .map(|ip: IpAddr| SocketAddr::new(ip, LISTEN_PORT));
    text.parse().or(ip).map_err(|_| NOT_AN_ADDRESS.to_owned())
}

fn normalize_tool_name(name: &str) -> Result<String> {
    let mut result = String::with_capacity(name.len() + 4);
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                result.push('_');
            }
            result.push(c.to_ascii_lowercase());
        } else {
            result.push(c);
        }
    }
    if !is_builtin_tool(&result) {
        bail!(
            "unknown tool '{}'. Valid tools: {}",
            name,
            all_builtin_tool_names().join(", ")
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::iter;

    use clap::{ArgAction, Command as ClapCommand, CommandFactory};
    use test_case::test_case;

    use super::*;
    use crate::remote::TargetError;

    const SESSION_ID: &str = "01965087-4c71-7f00-8000-000000000000";
    const GENERATED_HELP: &str = "help";
    const APPEND: &str = "You review the auth module only.";
    const REPLACE: &str = "You are a reviewer.";
    const PROMPT: &str = "fix it";
    const NO_REMOTE: &str = "--remote was not read";
    const NOT_REFUSED: &str = "a prompt was taken for a host";
    /// Visible flags `Cli::scoped_flags` leaves out: every run path reads them
    /// where they mean something, or they only shape output.
    const UNGUARDED_FLAGS: &[&str] = &[
        "print",
        "model",
        "verbose",
        "continue",
        "resume",
        "output-format",
        "input-format",
        "no-commands",
        "no-plugins",
        "no-jit",
        "yolo",
        "trust",
        "exit-on-done",
        "allowed-tools",
        "disallowed-tools",
        "session-id",
        "fork-session",
        "include-partial-messages",
        "background-timeout",
    ];

    fn snapshot_help(command: &mut ClapCommand, path: &str) {
        insta::assert_snapshot!(path.replace(' ', "_"), command.render_long_help());
        for sub in command
            .get_subcommands_mut()
            .filter(|sub| !sub.is_hide_set())
        {
            if sub.get_name() == GENERATED_HELP {
                continue;
            }
            let sub_path = format!("{path} {}", sub.get_name());
            snapshot_help(sub, &sub_path);
        }
    }

    #[test]
    fn help() {
        let mut command = Cli::command();
        command.build();
        snapshot_help(&mut command, "maki");
    }

    #[test_case("Read", "read")]
    #[test_case("Bash", "bash")]
    #[test_case("CodeExecution", "code_execution")]
    #[test_case("code_execution", "code_execution"; "snake_passthrough")]
    fn normalize_tool_name_valid_inputs(input: &str, expected: &str) {
        assert_eq!(normalize_tool_name(input).unwrap(), expected);
    }

    #[test]
    fn normalize_tool_name_rejects_unknown() {
        let result = normalize_tool_name("NonExistentTool");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown tool"));
    }

    #[test]
    fn normalize_tool_name_multi_edit_rejects_snake_variant() {
        assert!(normalize_tool_name("MultiEdit").is_err());
    }

    /// `--session-id` with `-c` stays legal: continue the latest, but write
    /// under this id.
    #[test_case(&["-c", "-r", SESSION_ID], false ; "two sessions to load")]
    #[test_case(&["-c", "-s", SESSION_ID], false ; "two sessions to load through the short alias")]
    #[test_case(&["-c", "--session", SESSION_ID], false ; "two sessions to load through the long alias")]
    #[test_case(&["-r"], true ; "bare resume opens the picker")]
    #[test_case(&["-c", "-r"], false ; "continue and bare resume conflict")]
    #[test_case(&["--fork-session"], false ; "a fork with nothing to fork")]
    #[test_case(&["--fork-session", "-c"], true ; "a fork of the latest")]
    #[test_case(&["--fork-session", "-r", SESSION_ID], true ; "a fork of a named session")]
    #[test_case(&["-c", "--session-id", SESSION_ID], true ; "a redirected continue")]
    fn session_flag_combinations(args: &[&str], accepted: bool) {
        let argv = iter::once("maki").chain(args.iter().copied());

        assert_eq!(Cli::try_parse_from(argv).is_ok(), accepted);
    }

    #[test_case(&["-p"], None ; "print_default_is_off")]
    #[test_case(&["-p", "--input-format", "stream-json"], None ; "sdk_default_is_off")]
    #[test_case(&["-p", "--input-format", "stream-json", "--background-timeout", "30"], Some(30) ; "sdk_set")]
    #[test_case(&["--exit-on-done"], Some(DEFAULT_BACKGROUND_TIMEOUT_SECS) ; "tui_default")]
    #[test_case(&["acp"], Some(DEFAULT_BACKGROUND_TIMEOUT_SECS) ; "acp_default_is_on")]
    #[test_case(&["-p", "--background-timeout", "30"], Some(30) ; "print_set")]
    #[test_case(&["--background-timeout", "0", "acp"], None ; "zero_turns_acp_off")]
    fn background_timeout_flag(args: &[&str], expected_secs: Option<u64>) {
        let argv = iter::once("maki").chain(args.iter().copied());

        let cli = Cli::try_parse_from(argv).unwrap();

        assert_eq!(
            cli.background_wait(),
            expected_secs.map(Duration::from_secs)
        );
    }

    #[test]
    fn background_timeout_past_the_cap_is_refused() {
        let too_long = (MAX_BACKGROUND_TIMEOUT_SECS + 1).to_string();

        assert!(Cli::try_parse_from(["maki", "-p", "--background-timeout", &too_long]).is_err());
    }

    #[test_case("0" ; "zero")]
    #[test_case("-1" ; "negative")]
    #[test_case("NaN" ; "nan")]
    #[test_case("inf" ; "infinite")]
    #[test_case("five" ; "not_a_number")]
    fn max_budget_usd_must_be_a_positive_amount(value: &str) {
        assert!(Cli::try_parse_from(["maki", "-p", "--max-budget-usd", value]).is_err());
    }

    #[test]
    fn max_budget_usd_reaches_the_config() {
        assert_eq!(
            parse(&["-p", "--max-budget-usd", "1.25"]).max_budget_usd,
            Some(1.25)
        );
    }

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(iter::once("maki").chain(args.iter().copied())).unwrap()
    }

    #[test_case(&["--append-system-prompt", APPEND], None ; "tui_append")]
    #[test_case(&["-p", "--append-system-prompt", APPEND], None ; "print_append")]
    #[test_case(&["-p", "--input-format", "stream-json", "--system-prompt", REPLACE], None ; "sdk_replace")]
    #[test_case(&["--append-system-prompt", APPEND, "acp"], None ; "acp_append")]
    #[test_case(&["--append-system-prompt", APPEND, "prompt"], None ; "prompt_append")]
    #[test_case(&["--system-prompt", "", "models"], None ; "empty_is_unset")]
    #[test_case(&["-p", "--max-turns", "3"], None ; "print_max_turns")]
    #[test_case(&["-p", "--max-budget-usd", "0.50"], None ; "print_max_budget_usd")]
    #[test_case(&["--max-budget-usd", "0.50"], Some("max-budget-usd") ; "tui_max_budget_usd")]
    #[test_case(&["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"], None ; "claude_agent_sdk_flags")]
    #[test_case(&["--append-system-prompt", APPEND, "models"], Some("append-system-prompt") ; "models_append")]
    #[test_case(&["--append-system-prompt", APPEND, "prompt", "research"], Some("append-system-prompt") ; "subagent_prompt_append")]
    #[test_case(&["--system-prompt", REPLACE, "prompt", "--tools"], Some("system-prompt") ; "tools_prompt_replace")]
    #[test_case(&["--max-turns", "3"], Some("max-turns") ; "tui_max_turns")]
    #[test_case(&["-p", "--permission-mode", "plan"], Some("permission-mode") ; "print_permission_mode")]
    #[test_case(&["--image", "a.png"], Some("image") ; "tui_image")]
    #[test_case(&["--remote", "box"], None ; "tui_remote")]
    #[test_case(&["--remote", "box", "--image", "a.png"], Some("image") ; "tui_remote_image")]
    #[test_case(&["--remote", "box", "acp"], Some("remote") ; "acp_remote")]
    fn run_path_flag_check(args: &[&str], rejected: Option<&'static str>) {
        let checked = parse(args).check_run_path_flags();

        assert_eq!(checked.err().map(|e| e.flag), rejected);
    }

    #[test_case(&["--remote"], None, None ; "alone")]
    #[test_case(&["--remote", "-c"], None, None ; "with_its_newest_session")]
    #[test_case(&["--remote", "box", PROMPT], Some("box"), Some(PROMPT) ; "a_prompt_behind_a_target")]
    #[test_case(&[PROMPT, "--remote"], None, Some(PROMPT) ; "a_prompt_ahead_of_the_flag")]
    #[test_case(&["--remote", "--", PROMPT], None, Some(PROMPT) ; "a_prompt_behind_the_options")]
    fn remote_takes_a_target_or_the_last_one(
        args: &[&str],
        target: Option<&str>,
        prompt: Option<&str>,
    ) {
        let cli = parse(args);
        let named = cli.remote.expect(NO_REMOTE);
        assert_eq!(named.map(|named| named.to_string()).as_deref(), target);
        assert_eq!(cli.initial_prompt.as_deref(), prompt);
    }

    #[test]
    fn a_prompt_is_never_taken_for_a_host() {
        let Err(refused) = Cli::try_parse_from(["maki", "--remote", PROMPT]) else {
            panic!("{NOT_REFUSED}");
        };
        let refused = refused.to_string();
        assert!(
            refused.contains(&TargetError::NotAHost.to_string()),
            "{refused}"
        );
    }

    /// The refusal names `rejected`: the flag, or for a script what it runs
    /// instead.
    #[test_case(&["-p", "--remote", "box"], Some("`ssh box 'env PATH=") ; "print")]
    #[test_case(&["-p", "--remote"], Some("`ssh HOST 'env PATH=") ; "print_without_a_target")]
    #[test_case(&["-p", "--input-format", "stream-json", "--remote", "box"], Some("`ssh box 'env PATH=") ; "sdk")]
    #[test_case(&["-p", "--remote", "maki://box/srv/app"], Some("`cd /srv/app && maki -p`") ; "print_at_a_port")]
    #[test_case(&["-p", "--max-turns", "3"], None ; "local_print")]
    #[test_case(&["--remote", "box", "-m", "a/b", "--yolo", "-c"], None ; "tui")]
    #[test_case(&["--remote", "box:/srv/app", "-r", SESSION_ID], None ; "tui_resume")]
    #[test_case(&["--remote", "box", "--append-system-prompt", APPEND], Some("--append-system-prompt") ; "tui_append")]
    #[test_case(&["--remote", "box", "--trust"], Some("--trust") ; "tui_trust")]
    #[test_case(&["--remote", "box", "--no-plugins"], Some("--no-plugins") ; "tui_no_plugins")]
    #[test_case(&["--remote", "box", "--session-id", SESSION_ID], None ; "tui_session_id")]
    #[test_case(&["--remote", "box", "-c", "--fork-session"], None ; "tui_fork")]
    #[test_case(&["--remote", "box", "--exit-on-done"], Some("--exit-on-done") ; "tui_exit_on_done")]
    #[test_case(&["--remote", "box", "--background-timeout", "9"], Some("--background-timeout") ; "tui_background_timeout")]
    #[test_case(&["acp", "--attach"], None ; "attached")]
    #[test_case(&["--background-timeout", "0", "acp", "--attach"], None ; "attached_background_timeout")]
    #[test_case(&["--session-id", SESSION_ID, "acp", "--attach"], Some("--session-id") ; "attached_session_id")]
    #[test_case(&["-c", "--fork-session", "acp", "--attach"], Some("--fork-session") ; "attached_fork")]
    #[test_case(&["--trust", "acp", "--attach"], Some("--trust") ; "attached_trust")]
    #[test_case(&["--no-plugins", "acp", "--attach"], Some("--no-plugins") ; "attached_no_plugins")]
    fn what_never_reaches_a_host_is_refused(args: &[&str], rejected: Option<&str>) {
        let refusal = parse(args)
            .check_remote_flags()
            .err()
            .map(|e| e.to_string());

        assert_eq!(refusal.is_some(), rejected.is_some(), "{refusal:?}");
        let refusal = refusal.unwrap_or_default();
        assert!(refusal.contains(rejected.unwrap_or_default()), "{refusal}");
    }

    #[test_case(&["acp", "--attach", "-m", "a/b"] ; "a_model")]
    #[test_case(&["acp", "--attach", "--yolo"] ; "yolo")]
    #[test_case(&["attach", "--", "/srv/app"] ; "attach_without_stdio")]
    #[test_case(&["attach", "--stdio"] ; "attach_without_a_folder")]
    #[test_case(&["serve"] ; "a_serve_by_hand")]
    #[test_case(&["serve", "--listen", "::1", "status"] ; "listen_and_status")]
    fn an_attach_flag_that_would_go_nowhere_is_refused(args: &[&str]) {
        let argv = iter::once("maki").chain(args.iter().copied());

        assert!(Cli::try_parse_from(argv).is_err());
    }

    #[test_case("100.64.0.5", Some("100.64.0.5:7777") ; "an_address")]
    #[test_case("0.0.0.0:80", Some("0.0.0.0:80") ; "every_network_and_a_port")]
    #[test_case("::1", Some("[::1]:7777") ; "ipv6")]
    #[test_case("[::1]:80", Some("[::1]:80") ; "ipv6_and_a_port")]
    #[test_case("box", None ; "a_name")]
    #[test_case("localhost:80", None ; "a_name_and_a_port")]
    #[test_case(":80", None ; "a_port_alone")]
    #[test_case("", None ; "nothing")]
    fn listen_takes_an_address(address: &str, expected: Option<&str>) {
        let parsed = Cli::try_parse_from(["maki", "serve", "--listen", address]).ok();
        let listens = parsed.and_then(|cli| match cli.command {
            Some(Command::Serve { listen, .. }) => listen.flatten(),
            _ => None,
        });

        assert_eq!(listens.map(|it| it.to_string()).as_deref(), expected);
    }

    /// It is up to the user who can knock, so `maki serve` says what to choose from.
    #[test]
    fn listen_has_no_default_address() {
        let cli = parse(&["serve", "--listen"]);

        assert!(matches!(
            cli.command,
            Some(Command::Serve {
                listen: Some(None),
                action: None
            })
        ));
    }

    #[test]
    fn every_visible_flag_is_placed() {
        let scoped = parse(&[]).scoped_flags().map(|flag| flag.name);
        let command = Cli::command();
        let flags: Vec<&str> = command
            .get_arguments()
            .filter(|arg| {
                !arg.is_hide_set()
                    && !matches!(arg.get_action(), ArgAction::Help | ArgAction::Version)
            })
            .filter_map(|arg| arg.get_long())
            .collect();
        for flag in &flags {
            assert!(
                scoped.contains(flag) || UNGUARDED_FLAGS.contains(flag),
                "--{flag}: add it to `Cli::scoped_flags` if a run path ignores it, else to UNGUARDED_FLAGS, then to the matrix in site/docs/content/cli/_index.md"
            );
        }
        for name in scoped.iter().chain(UNGUARDED_FLAGS) {
            assert!(flags.contains(name), "--{name} is not a flag");
        }
    }
}
