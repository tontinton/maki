use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum, value_parser};
use color_eyre::Result;
use color_eyre::eyre::bail;
use thiserror::Error;

use maki_agent::tools::{all_builtin_tool_names, is_builtin_tool};
use maki_agent::{HostPrompt, SubagentMode};
use maki_config::AgentConfig;

use crate::print::OutputFormat;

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
#[error("--{flag} has no effect with {path}. It applies to: {supported}")]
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

#[derive(Clone, Copy, ValueEnum, Default, PartialEq, Eq, Debug)]
pub enum SessionExportFormat {
    #[default]
    Json,
    Atif,
}

#[derive(Clone, Copy, ValueEnum, Default, PartialEq, Eq, Debug)]
pub enum SubagentExport {
    #[default]
    Inline,
    Split,
    Off,
}

impl From<SubagentExport> for SubagentMode {
    fn from(mode: SubagentExport) -> Self {
        match mode {
            SubagentExport::Inline => Self::Inline,
            SubagentExport::Split => Self::Split,
            SubagentExport::Off => Self::Off,
        }
    }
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

    /// Resume the most recent session in this directory
    #[arg(short = 'c', long = "continue")]
    pub continue_session: bool,

    /// Resume a specific session by its ID
    #[arg(
        short = 'r',
        long,
        visible_short_alias = 's',
        visible_alias = "session"
    )]
    pub resume: Option<String>,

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
    fn scoped_flags(&self) -> [ScopedFlag; 6] {
        let host_prompt = self.host_prompt();
        [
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
    /// Write a session as a portable document
    Export {
        /// Session ID (see `maki session list`)
        #[arg(value_name = "SESSION_ID")]
        session_id: String,
        /// Document format: the JSON transcript or ATIF trajectories
        #[arg(long, value_enum, default_value_t = SessionExportFormat::Json)]
        format: SessionExportFormat,
        /// Where to write: a file for one ATIF document, a directory for split
        /// subagents or extracted media. Defaults to stdout
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
        /// Subagent transcripts: inline in the root document, one file each, or left out
        #[arg(long, value_enum, default_value_t = SubagentExport::Inline)]
        atif_subagents: SubagentExport,
        /// Include the system prompt in the ATIF agent metadata
        #[arg(long)]
        include_system_prompt: bool,
        /// Include host bookkeeping messages (observations, context updates) as ATIF system steps
        #[arg(long)]
        include_host_messages: bool,
        /// Write images to files under images/ next to the output instead of placeholders
        #[arg(long)]
        extract_media: bool,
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
    use clap::{ArgAction, Command as ClapCommand, CommandFactory};
    use test_case::test_case;

    use super::*;

    const SESSION_ID: &str = "01965087-4c71-7f00-8000-000000000000";
    const GENERATED_HELP: &str = "help";
    const APPEND: &str = "You review the auth module only.";
    const REPLACE: &str = "You are a reviewer.";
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
        for sub in command.get_subcommands_mut() {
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
    #[test_case(&["--fork-session"], false ; "a fork with nothing to fork")]
    #[test_case(&["--fork-session", "-c"], true ; "a fork of the latest")]
    #[test_case(&["--fork-session", "-r", SESSION_ID], true ; "a fork of a named session")]
    #[test_case(&["-c", "--session-id", SESSION_ID], true ; "a redirected continue")]
    fn session_flag_combinations(args: &[&str], accepted: bool) {
        let argv = std::iter::once("maki").chain(args.iter().copied());

        assert_eq!(Cli::try_parse_from(argv).is_ok(), accepted);
    }

    #[test]
    fn session_export_defaults_to_the_json_transcript() {
        let Some(Command::Session {
            action:
                SessionAction::Export {
                    format,
                    output,
                    atif_subagents,
                    include_system_prompt,
                    include_host_messages,
                    extract_media,
                    ..
                },
        }) = parse(&["session", "export", SESSION_ID]).command
        else {
            panic!("session export");
        };

        assert_eq!(format, SessionExportFormat::Json);
        assert!(output.is_none());
        assert_eq!(atif_subagents, SubagentExport::Inline);
        assert!(!include_system_prompt);
        assert!(!include_host_messages);
        assert!(!extract_media);
    }

    #[test]
    fn session_export_parses_the_atif_flags() {
        let Some(Command::Session {
            action:
                SessionAction::Export {
                    format,
                    output,
                    atif_subagents,
                    include_system_prompt,
                    include_host_messages,
                    extract_media,
                    ..
                },
        }) = parse(&[
            "session",
            "export",
            SESSION_ID,
            "--format",
            "atif",
            "--output",
            "out",
            "--atif-subagents",
            "split",
            "--include-system-prompt",
            "--include-host-messages",
            "--extract-media",
        ])
        .command
        else {
            panic!("session export");
        };

        assert_eq!(format, SessionExportFormat::Atif);
        assert_eq!(output, Some(PathBuf::from("out")));
        assert_eq!(atif_subagents, SubagentExport::Split);
        assert!(include_system_prompt);
        assert!(include_host_messages);
        assert!(extract_media);
    }

    #[test_case(&["-p"], None ; "print_default_is_off")]
    #[test_case(&["-p", "--input-format", "stream-json"], None ; "sdk_default_is_off")]
    #[test_case(&["-p", "--input-format", "stream-json", "--background-timeout", "30"], Some(30) ; "sdk_set")]
    #[test_case(&["--exit-on-done"], Some(DEFAULT_BACKGROUND_TIMEOUT_SECS) ; "tui_default")]
    #[test_case(&["acp"], Some(DEFAULT_BACKGROUND_TIMEOUT_SECS) ; "acp_default_is_on")]
    #[test_case(&["-p", "--background-timeout", "30"], Some(30) ; "print_set")]
    #[test_case(&["--background-timeout", "0", "acp"], None ; "zero_turns_acp_off")]
    fn background_timeout_flag(args: &[&str], expected_secs: Option<u64>) {
        let argv = std::iter::once("maki").chain(args.iter().copied());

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
        Cli::try_parse_from(std::iter::once("maki").chain(args.iter().copied())).unwrap()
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
    fn run_path_flag_check(args: &[&str], rejected: Option<&'static str>) {
        let checked = parse(args).check_run_path_flags();

        assert_eq!(checked.err().map(|e| e.flag), rejected);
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
