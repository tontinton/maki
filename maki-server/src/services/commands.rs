//! Slash commands. The host advertises them as `Commands`, a frontend sends
//! a pick back as plain prompt text, and the host expands it, so the names
//! here are exactly what the TUI palette accepts after the `/`.

use std::fmt;
use std::iter;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::command::{
    COMMAND_PREFIX, COMPACT_DESCRIPTION, COMPACT_NAME, CustomCommand, PromptCommand,
    discover_commands,
};
use maki_agent::headless::SessionInput;
use maki_agent::mcp::McpHandle;
use maki_agent::{
    AgentInput, AgentMode, ImageSource, InputSource, McpPromptInfo, McpPromptRef,
    McpSnapshotReader, SessionDefaults,
};
use maki_protocol::CommandInfo;
use tokio::task::{JoinHandle, spawn_blocking};
use tracing::warn;

const COMPACT_HINT: &str = "optional guidance";
const COMMAND_GONE: &str = "the session no longer offers the command";
const CUSTOM_ARGS_HINT: &str = "arguments";

#[derive(Debug, PartialEq)]
enum Invocation {
    Compact { instructions: Option<String> },
    Prompt { message: String },
    McpPrompt(McpPromptRef),
}

/// What a prompt's leading command makes of it in the queue.
#[derive(Debug, PartialEq)]
pub enum Queued {
    /// `/compact`, with its guidance.
    Compact(Option<String>),
    /// Another command, by the name it was typed with. It expands in
    /// [`SessionCommands::input`] when it runs, if it is still offered then.
    Command(String),
    /// Text for the model.
    Prompt,
}

/// Which of a prompt's content rides its message.
pub enum Attached {
    /// All of it: no command led the prompt.
    All,
    /// Everything after the leading text the command came from.
    AfterCommand,
}

/// The commands a session offers: the custom ones read when it opened, and
/// the prompts of its MCP servers.
pub struct SessionCommands {
    custom: Arc<[CustomCommand]>,
    prompts: McpSnapshotReader,
}

impl SessionCommands {
    pub fn new(custom: Arc<[CustomCommand]>, prompts: McpSnapshotReader) -> Self {
        Self { custom, prompts }
    }

    /// Read once, like the TUI does at launch. The custom commands come off
    /// the disk, so they are read on the blocking pool.
    pub async fn discover(enabled: bool, cwd: PathBuf, mcp: Option<&McpHandle>) -> Self {
        let custom = if enabled {
            discover_custom(cwd).await
        } else {
            Arc::default()
        };
        let prompts = mcp.map_or_else(McpSnapshotReader::empty, McpHandle::reader);
        Self::new(custom, prompts)
    }

    /// The full list, since each update replaces whatever the frontend had,
    /// and the MCP generation it was read at, for [`Self::watch`].
    pub fn list(&self) -> (Vec<CommandInfo>, u64) {
        let snapshot = self.prompts.load_full();
        (
            available(&self.custom, &snapshot.prompts),
            snapshot.generation,
        )
    }

    /// Hands `notify` the list again once `mcp` is up, if its prompts moved
    /// since generation `seen`.
    pub fn watch(
        &self,
        mcp: McpHandle,
        seen: u64,
        notify: impl FnOnce(Vec<CommandInfo>) + Send + 'static,
    ) -> JoinHandle<()> {
        let custom = Arc::clone(&self.custom);
        tokio::spawn(async move {
            mcp.ready().await;
            let snapshot = mcp.reader().load_full();
            if snapshot.generation != seen {
                notify(available(&custom, &snapshot.prompts));
            }
        })
    }

    /// How a prompt whose text is `text` queues. `Err` is the usage line of a
    /// known command that cannot run as typed.
    pub fn queued(&self, text: &str) -> Result<Queued, String> {
        let snapshot = self.prompts.load_full();
        Ok(match parse(text, &self.custom, &snapshot.prompts)? {
            None => Queued::Prompt,
            Some(Invocation::Compact { instructions }) => Queued::Compact(instructions),
            Some(Invocation::Prompt { .. } | Invocation::McpPrompt(_)) => Queued::Command(
                split(text)
                    .map(|(name, _)| name.to_owned())
                    .unwrap_or_default(),
            ),
        })
    }

    /// What a prompt whose first text is `command_line` hands the session.
    /// `command` is the name it queued as a command under, if it did.
    /// `content` reads the prompt's text and images. A compaction reads none.
    /// `Err` is a usage message for a command that cannot run, or one that
    /// is no longer offered: the frontend shows it, ends the prompt, and
    /// adds nothing to the history.
    pub fn input(
        &self,
        command_line: &str,
        command: Option<&str>,
        content: impl FnOnce(Attached) -> (String, Vec<ImageSource>),
        mode: &AgentMode,
        defaults: SessionDefaults,
        source: InputSource,
    ) -> Result<SessionInput, String> {
        let snapshot = self.prompts.load_full();
        let prompt_input = |lead: &str,
                            (attached, images): (String, Vec<ImageSource>),
                            prompt: Option<McpPromptRef>| {
            let mut message = lead.to_owned();
            if !attached.is_empty() {
                if !message.is_empty() {
                    message.push('\n');
                }
                message.push_str(&attached);
            }
            let mut input =
                AgentInput::from_defaults(message, mode.clone(), images, defaults, source);
            input.prompt = prompt.map(Box::new);
            SessionInput::Prompt(input)
        };
        let input = match parse(command_line, &self.custom, &snapshot.prompts)? {
            None => match command {
                Some(name) => return Err(format!("{COMMAND_GONE}: {COMMAND_PREFIX}{name}")),
                None => prompt_input("", content(Attached::All), None),
            },
            Some(Invocation::Compact { instructions }) => SessionInput::Compact(instructions),
            Some(Invocation::Prompt { message }) => {
                prompt_input(&message, content(Attached::AfterCommand), None)
            }
            Some(Invocation::McpPrompt(prompt)) => prompt_input(
                command_line.trim(),
                content(Attached::AfterCommand),
                Some(prompt),
            ),
        };
        Ok(input)
    }
}

async fn discover_custom(cwd: PathBuf) -> Arc<[CustomCommand]> {
    match spawn_blocking(move || discover_commands(&cwd)).await {
        Ok(found) => Arc::from(found),
        Err(e) => {
            warn!(error = %e, "custom command discovery failed");
            Arc::default()
        }
    }
}

/// In the order lookups try them, so the first of two names that differ only
/// in case wins both in the advertised list and in [`parse`].
enum Command<'a> {
    Compact,
    Prompt(PromptCommand<'a>),
}

impl Command<'_> {
    fn is_named(&self, typed: &str) -> bool {
        match self {
            Self::Compact => COMPACT_NAME.eq_ignore_ascii_case(typed),
            Self::Prompt(command) => command.is_named(typed),
        }
    }

    fn takes_args(&self) -> bool {
        match self {
            Self::Compact => true,
            Self::Prompt(command) => command.takes_args(),
        }
    }

    fn description(&self) -> &str {
        match self {
            Self::Compact => COMPACT_DESCRIPTION,
            Self::Prompt(command) => command.description(),
        }
    }

    fn hint(&self) -> String {
        match self {
            Self::Compact => COMPACT_HINT.to_owned(),
            Self::Prompt(PromptCommand::Custom(cmd)) => cmd
                .argument_hint
                .as_deref()
                .unwrap_or(CUSTOM_ARGS_HINT)
                .to_owned(),
            Self::Prompt(PromptCommand::Mcp(prompt)) => mcp_hint(prompt),
        }
    }
}

impl fmt::Display for Command<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Compact => f.write_str(COMPACT_NAME),
            Self::Prompt(command) => write!(f, "{command}"),
        }
    }
}

fn mcp_hint(prompt: &McpPromptInfo) -> String {
    let mut hint = String::new();
    for arg in &prompt.arguments {
        if !hint.is_empty() {
            hint.push(' ');
        }
        let (open, close) = if arg.required { ('<', '>') } else { ('[', ']') };
        hint.push(open);
        hint.push_str(&arg.name);
        hint.push(close);
    }
    hint
}

fn commands<'a>(
    custom: &'a [CustomCommand],
    prompts: &'a [McpPromptInfo],
) -> impl Iterator<Item = Command<'a>> {
    iter::once(Command::Compact)
        .chain(PromptCommand::catalog(custom, prompts).map(|(_, command)| Command::Prompt(command)))
}

/// A name that matches an earlier one case-blind is left out, as [`parse`]
/// could never reach it. Only a command that takes arguments has a hint.
fn available(custom: &[CustomCommand], prompts: &[McpPromptInfo]) -> Vec<CommandInfo> {
    let mut available: Vec<CommandInfo> = Vec::new();
    for command in commands(custom, prompts) {
        let name = command.to_string();
        if available
            .iter()
            .any(|known| known.name.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        available.push(CommandInfo {
            hint: command.takes_args().then(|| command.hint()),
            max_args: (!command.takes_args()).then_some(0),
            description: command.description().to_owned(),
            name,
            plugin: false,
        });
    }
    available
}

/// {text} is the prompt's first block when that block is text: a command has
/// to lead the prompt. The frontend attaches every later block (resource
/// links, embedded resources, images, more text) to the resulting message as
/// it does for a plain prompt. [`Invocation::Compact`] has no message, so it
/// drops them.
///
/// `Ok(None)` hands the prompt to the model unchanged: no leading `/`, a name
/// nothing registered (`/usr/bin ...`), or arguments for a command that takes
/// none (like the TUI, which then sends the line as text). Names match
/// case-blind and arguments arrive trimmed. Zed only sends advertised names in
/// their exact case, the case-blind match serves other clients.
///
/// `Err` is a known command it cannot run, such as an MCP prompt missing a
/// required argument.
fn parse(
    text: &str,
    custom: &[CustomCommand],
    prompts: &[McpPromptInfo],
) -> Result<Option<Invocation>, String> {
    let Some((name, args)) = split(text) else {
        return Ok(None);
    };
    let Some(command) = commands(custom, prompts).find(|command| command.is_named(name)) else {
        return Ok(None);
    };
    if !args.is_empty() && !command.takes_args() {
        return Ok(None);
    }
    Ok(Some(match command {
        Command::Compact => Invocation::Compact {
            instructions: (!args.is_empty()).then(|| args.to_owned()),
        },
        Command::Prompt(PromptCommand::Custom(cmd)) => Invocation::Prompt {
            message: cmd.render(args),
        },
        Command::Prompt(PromptCommand::Mcp(prompt)) => Invocation::McpPrompt(prompt.resolve(args)?),
    }))
}

/// The name and trimmed arguments of a line that leads with a `/`.
pub(crate) fn split(text: &str) -> Option<(&str, &str)> {
    let line = text.trim().strip_prefix(COMMAND_PREFIX)?;
    Some(
        line.split_once(char::is_whitespace)
            .map_or((line, ""), |(name, args)| (name, args.trim())),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use maki_agent::command::{APPENDED_ARGUMENTS_LABEL, CommandScope};
    use maki_agent::mcp::USAGE_PREFIX;
    use test_case::test_case;

    use super::*;

    const REVIEW: &str = "review";
    const REVIEW_HINT: &str = "<file>";
    const REVIEW_CONTENT: &str = "Review $ARGUMENTS";
    const REVIEW_DESCRIPTION: &str = "Code review";
    const FIX: &str = "fix";
    const FIX_CONTENT: &str = "Fix the code";
    const NOTES: &str = "notes";
    const NOTES_CONTENT: &str = "Notes on $ARGUMENTS";
    const TODO: &str = "todo";
    const TODO_HINT: &str = "<topic>";
    const TODO_CONTENT: &str = "List the open todos";
    const GREET: &str = "srv:greet";
    const GREET_QUALIFIED: &str = "srv.greet";
    const GREET_HINT: &str = "<name> [tone]";
    const GREET_DESCRIPTION: &str = "Say hello";
    const PING: &str = "srv:ping";
    const PING_QUALIFIED: &str = "srv.ping";
    const SPACED: &str = "srv:say hi";
    const SPACED_QUALIFIED: &str = "srv.say hi";
    const COLLIDING_PROMPT: &str = "USER:fix";
    const COLLIDING_QUALIFIED: &str = "user.fix";
    const NAME_ARG: &str = "name";
    const TONE_ARG: &str = "tone";
    const PROJECT_REVIEW: &str = "project:review";
    const USER_FIX: &str = "user:fix";
    const USER_NOTES: &str = "user:notes";
    const USER_TODO: &str = "user:todo";
    const SRC_MAIN: &str = "src/main.rs";
    const REVIEW_SRC_MAIN: &str = "Review src/main.rs";
    const GUIDANCE: &str = "keep the test plan";

    fn custom_command(
        name: &str,
        scope: CommandScope,
        content: &str,
        hint: Option<&str>,
        accepts_args: bool,
    ) -> CustomCommand {
        CustomCommand {
            name: name.into(),
            description: String::new(),
            content: content.into(),
            scope,
            accepts_args,
            argument_hint: hint.map(Into::into),
        }
    }

    fn sample_custom() -> Vec<CustomCommand> {
        let review = CustomCommand {
            description: REVIEW_DESCRIPTION.into(),
            ..custom_command(
                REVIEW,
                CommandScope::Project,
                REVIEW_CONTENT,
                Some(REVIEW_HINT),
                true,
            )
        };
        vec![
            review,
            custom_command(FIX, CommandScope::User, FIX_CONTENT, None, false),
            custom_command(NOTES, CommandScope::User, NOTES_CONTENT, None, true),
            custom_command(
                TODO,
                CommandScope::User,
                TODO_CONTENT,
                Some(TODO_HINT),
                true,
            ),
        ]
    }

    fn sample_prompts() -> Vec<McpPromptInfo> {
        let greet = McpPromptInfo {
            description: GREET_DESCRIPTION.into(),
            ..McpPromptInfo::new(
                GREET,
                GREET_QUALIFIED,
                &[(NAME_ARG, true), (TONE_ARG, false)],
            )
        };
        vec![
            greet,
            McpPromptInfo::new(PING, PING_QUALIFIED, &[]),
            McpPromptInfo::new(SPACED, SPACED_QUALIFIED, &[]),
        ]
    }

    fn advertised(name: &str) -> CommandInfo {
        available(&sample_custom(), &sample_prompts())
            .into_iter()
            .find(|c| c.name == name)
            .unwrap()
    }

    fn run(text: &str) -> Result<Option<Invocation>, String> {
        parse(text, &sample_custom(), &sample_prompts())
    }

    fn prompt_ref(qualified_name: &str, arguments: &[(&str, &str)]) -> McpPromptRef {
        McpPromptRef {
            qualified_name: qualified_name.into(),
            arguments: arguments
                .iter()
                .map(|&(k, v)| (k.into(), v.into()))
                .collect::<HashMap<_, _>>(),
        }
    }

    #[test]
    fn advertises_every_typable_command_without_slash() {
        let names: Vec<_> = available(&sample_custom(), &sample_prompts())
            .into_iter()
            .map(|c| c.name)
            .collect();
        let expected = [
            COMPACT_NAME,
            PROJECT_REVIEW,
            USER_FIX,
            USER_NOTES,
            USER_TODO,
            GREET,
            PING,
        ];
        assert_eq!(names, expected);
    }

    #[test]
    fn case_blind_collision_keeps_the_first() {
        let custom = [custom_command(
            FIX,
            CommandScope::User,
            FIX_CONTENT,
            None,
            false,
        )];
        let prompts = [McpPromptInfo::new(
            COLLIDING_PROMPT,
            COLLIDING_QUALIFIED,
            &[],
        )];
        let names: Vec<_> = available(&custom, &prompts)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, [COMPACT_NAME, USER_FIX]);
        assert_eq!(
            parse(&format!("/{COLLIDING_PROMPT}"), &custom, &prompts),
            Ok(Some(Invocation::Prompt {
                message: FIX_CONTENT.into()
            }))
        );
    }

    #[test_case(COMPACT_NAME, Some(COMPACT_HINT) ; "compact_takes_guidance")]
    #[test_case(PROJECT_REVIEW, Some(REVIEW_HINT) ; "custom_hint_from_frontmatter")]
    #[test_case(USER_NOTES, Some(CUSTOM_ARGS_HINT) ; "custom_placeholder_without_hint")]
    #[test_case(USER_FIX, None ; "custom_without_args")]
    #[test_case(GREET, Some(GREET_HINT) ; "mcp_prompt_args")]
    #[test_case(PING, None ; "mcp_prompt_without_args")]
    fn advertised_hint(name: &str, expected: Option<&str>) {
        assert_eq!(advertised(name).hint.as_deref(), expected);
    }

    /// None for just those that [`parse`] reads no arguments for.
    #[test_case(COMPACT_NAME, None ; "compact")]
    #[test_case(USER_NOTES, None ; "custom_with_args")]
    #[test_case(USER_FIX, Some(0) ; "custom_without_args")]
    #[test_case(GREET, None ; "mcp_prompt_with_args")]
    #[test_case(PING, Some(0) ; "mcp_prompt_without_args")]
    fn advertised_max_args(name: &str, expected: Option<u32>) {
        assert_eq!(advertised(name).max_args, expected);
    }

    #[test_case(PROJECT_REVIEW, REVIEW_DESCRIPTION ; "custom_own_description")]
    #[test_case(USER_FIX, FIX_CONTENT ; "custom_falls_back_to_body")]
    #[test_case(GREET, GREET_DESCRIPTION ; "mcp_own_description")]
    #[test_case(PING, PING ; "mcp_falls_back_to_name")]
    fn advertised_description(name: &str, expected: &str) {
        assert_eq!(advertised(name).description, expected);
    }

    #[test_case("/compact", None ; "no_guidance")]
    #[test_case("  /COMPACT \n", None ; "case_and_whitespace")]
    #[test_case("/compact   keep the test plan  ", Some(GUIDANCE) ; "guidance_trimmed")]
    #[test_case("/compact\tkeep the test plan", Some(GUIDANCE) ; "tab_separator")]
    #[test_case("/compact\u{3000}keep the test plan", Some(GUIDANCE) ; "unicode_separator")]
    #[test_case("/compact\nkeep it\nshort", Some("keep it\nshort") ; "multiline_guidance")]
    fn parses_compact(text: &str, expected: Option<&str>) {
        let instructions = expected.map(Into::into);
        assert_eq!(run(text), Ok(Some(Invocation::Compact { instructions })));
    }

    #[test_case("/project:review src/main.rs", REVIEW_SRC_MAIN ; "renders_args")]
    #[test_case(" /Project:REVIEW \t src/main.rs ", REVIEW_SRC_MAIN ; "case_and_whitespace")]
    #[test_case("/project:review", "Review " ; "args_optional")]
    #[test_case("/user:fix", FIX_CONTENT ; "no_args")]
    #[test_case("/user:todo", TODO_CONTENT ; "hint_without_placeholder_no_args")]
    fn parses_custom_command(text: &str, expected: &str) {
        let message = expected.into();
        assert_eq!(run(text), Ok(Some(Invocation::Prompt { message })));
    }

    #[test]
    fn custom_command_without_placeholder_appends_args() {
        let message = format!("{TODO_CONTENT}\n\n{APPENDED_ARGUMENTS_LABEL} {SRC_MAIN}");
        assert_eq!(
            run(&format!("/{USER_TODO} {SRC_MAIN}")),
            Ok(Some(Invocation::Prompt { message }))
        );
    }

    #[test_case("/srv:greet bob", &[(NAME_ARG, "bob")] ; "required_only")]
    #[test_case("/SRV:Greet  bob  very formal ", &[(NAME_ARG, "bob"), (TONE_ARG, "very formal")] ; "last_takes_rest")]
    fn parses_mcp_prompt(text: &str, arguments: &[(&str, &str)]) {
        let expected = Invocation::McpPrompt(prompt_ref(GREET_QUALIFIED, arguments));
        assert_eq!(run(text), Ok(Some(expected)));
    }

    #[test]
    fn mcp_prompt_missing_required_arg_is_rejected() {
        assert_eq!(
            run(&format!("/{GREET}")).unwrap_err(),
            format!("{USAGE_PREFIX} /{GREET} <{NAME_ARG}>")
        );
    }

    fn session_commands(custom: Vec<CustomCommand>) -> SessionCommands {
        SessionCommands::new(Arc::from(custom), McpSnapshotReader::empty())
    }

    fn input_of(
        commands: &SessionCommands,
        text: &str,
        command: Option<&str>,
    ) -> Result<SessionInput, String> {
        commands.input(
            text,
            command,
            |_| (text.to_owned(), Vec::new()),
            &AgentMode::Build,
            SessionDefaults::default(),
            InputSource::Headless,
        )
    }

    #[test_case("/user:fix", Queued::Command(USER_FIX.into()) ; "command_by_its_typed_name")]
    #[test_case("/compact", Queued::Compact(None) ; "compact")]
    #[test_case("/usr/bin is broken", Queued::Prompt ; "plain_text")]
    fn queues_as(text: &str, expected: Queued) {
        assert_eq!(session_commands(sample_custom()).queued(text), Ok(expected));
    }

    /// Text queued as a command whose command left before its turn fails,
    /// rather than reaching the model as the bare command line. Text that
    /// never was a command still goes to the model.
    #[test_case(Some(USER_FIX), false ; "command_gone")]
    #[test_case(None, true ; "never_a_command")]
    fn input_once_the_command_is_gone(command: Option<&str>, runs: bool) {
        let gone = session_commands(Vec::new());
        let input = input_of(&gone, &format!("/{USER_FIX}"), command);
        assert_eq!(input.is_ok(), runs);
        if let Err(message) = input {
            assert!(message.starts_with(COMMAND_GONE), "{message}");
        }
    }

    #[test_case("/usr/bin is broken" ; "absolute_path")]
    #[test_case("/unknowncmd" ; "unknown_command")]
    #[test_case("/comp" ; "prefix_is_not_fuzzy")]
    #[test_case("/compact!" ; "bang")]
    #[test_case("/ compact" ; "space_after_slash")]
    #[test_case("/" ; "bare_slash")]
    #[test_case("" ; "empty")]
    #[test_case("compact" ; "no_slash")]
    #[test_case("please /compact" ; "slash_mid_text")]
    #[test_case("/user:fix now" ; "args_for_custom_without_args")]
    #[test_case("/user:fix\nand the docs too" ; "body_after_custom_without_args")]
    #[test_case("/srv:ping now" ; "args_for_prompt_without_args")]
    #[test_case("/srv:say hi" ; "untypable_prompt")]
    fn passes_through(text: &str) {
        assert_eq!(run(text), Ok(None));
    }
}
