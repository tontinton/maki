use std::mem;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use maki_agent::command::COMPACT_DESCRIPTION;
use maki_lua::{LuaCommandInfo, LuaCommandReader, Missing, Permission, PluginReach, SENDS_PROMPT};
use maki_protocol::CommandInfo;
use nucleo::pattern::{CaseMatching, Normalization};
use nucleo::{Config, Matcher, Nucleo, Utf32String};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use crate::components::Needs;
use crate::components::input::{COMMAND_PREFIX, sent_text};
use crate::text_buffer::TextBuffer;
use crate::theme;

const TICK_TIMEOUT_MS: u64 = 10;
pub(crate) const USER_ONLY_SUFFIX: &str = " can only be run by you";
const STARTS_TURNS: PluginAccess = PluginAccess::Needs(&[Permission::Agent]);
/// A prompt starts a turn and adds to the transcript, like `maki.session.prompt`.
pub const SUBMITS_PROMPT: PluginAccess = PluginAccess::Needs(PROMPT_NEEDS);
pub(crate) const PROMPT_NEEDS: &[Permission] = SENDS_PROMPT;
const WRITES_SESSION: PluginAccess = PluginAccess::Needs(&[Permission::SessionWrite]);
const CHANGES_SETTINGS: PluginAccess = PluginAccess::Needs(&[Permission::SessionSettings]);

/// What a plugin must hold to run a command through `maki.api.run_command`.
/// Typing a command is the user saying yes, so none of this applies there.
///
/// Mirror the guard on the Lua API that does the same thing: looser is a side
/// door around it, stricter only sends plugins to the API instead. That is why
/// `/model` and `/fast` need `session_settings`, as `maki.model.set` does.
/// So do `/cd` and `/workflow`: no API mirrors them, but they change where the
/// session's tools run and which tools it has.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PluginAccess {
    /// Only what changes the view, never how a session runs or what it holds.
    Open,
    /// Every one of them.
    Needs(&'static [Permission]),
    /// These move a security boundary: what runs without asking, which config
    /// loads, which code is installed. No grant unlocks them.
    UserOnly,
}

impl PluginAccess {
    /// Why {caller} may not do {what}, or `None` when it may. Every refusal a
    /// plugin gets for something the user could have typed reads this way.
    pub(crate) fn refusal(self, what: &str, caller: &PluginReach) -> Option<String> {
        match self {
            Self::Open => None,
            Self::Needs(needed) => needed
                .iter()
                .find(|&&perm| !caller.is_allowed(perm))
                .map(|&perm| Missing::Permission(perm).refusal(what)),
            Self::UserOnly => Some(format!("{what}{USER_ONLY_SUFFIX}")),
        }
    }
}

pub struct BuiltinCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub max_args: usize,
    /// A typed `!` filters the palette down to commands that read one, so no
    /// handler can be reached by a bang it ignores.
    pub bang: bool,
    pub plugin_access: PluginAccess,
    pub needs: Needs,
}

pub const BUILTIN_COMMANDS: &[BuiltinCommand] = &[
    BuiltinCommand {
        name: "/compact",
        description: COMPACT_DESCRIPTION,
        max_args: usize::MAX,
        bang: false,
        plugin_access: SUBMITS_PROMPT,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/new",
        description: "Start a new session",
        max_args: 0,
        bang: true,
        plugin_access: WRITES_SESSION,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/fork",
        description: "Fork this session and switch to the copy",
        max_args: 0,
        bang: false,
        plugin_access: WRITES_SESSION,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/help",
        description: "Show keybindings",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::Open,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/usage",
        description: "Show token usage breakdown",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::Open,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/queue",
        description: "Remove items from queue",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::Open,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/model",
        description: "Switch model",
        max_args: 0,
        bang: false,
        plugin_access: CHANGES_SETTINGS,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/theme",
        description: "Switch color theme",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::Open,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/mcp",
        description: "Configure MCP servers",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::Open,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/login",
        description: "Authenticate with an LLM provider",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::Open,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/cd",
        description: "Change working directory",
        max_args: 1,
        bang: false,
        plugin_access: CHANGES_SETTINGS,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/btw",
        description: "Ask a quick question (no tools, no history pollution)",
        max_args: usize::MAX,
        bang: false,
        plugin_access: STARTS_TURNS,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/yolo",
        description: "Toggle YOLO mode (skip all permission prompts)",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::UserOnly,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/fast",
        description: "Toggle fast mode (Anthropic Opus or Codex subscription models)",
        max_args: 0,
        bang: false,
        plugin_access: CHANGES_SETTINGS,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/context",
        description: "Show or cap the context window (N: this session, model N: this model, default: clear)",
        max_args: 2,
        bang: false,
        plugin_access: CHANGES_SETTINGS,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/workflow",
        description: "Toggle workflow mode (task callable inside code_execution)",
        max_args: 0,
        bang: false,
        plugin_access: CHANGES_SETTINGS,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/exit",
        description: "Exit the application",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::Open,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/reload",
        description: "Reload plugins and config (! stops background tasks)",
        max_args: 0,
        bang: true,
        plugin_access: PluginAccess::Open,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/trust",
        description: "Trust this folder: load its project config and save project answers",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::UserOnly,
        needs: Needs::Nothing,
    },
    BuiltinCommand {
        name: "/permissions",
        description: "View and remove permission rules",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::UserOnly,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/terminal",
        description: "Open a shell where the session runs (exit comes back)",
        max_args: 0,
        bang: false,
        plugin_access: PluginAccess::UserOnly,
        needs: Needs::Session,
    },
    BuiltinCommand {
        name: "/packupdate",
        description: "Update packages (++lockfile, ! skips review)",
        max_args: 2,
        bang: true,
        plugin_access: PluginAccess::UserOnly,
        needs: Needs::OwnHost,
    },
    BuiltinCommand {
        name: "/packdel",
        description: "Remove undeclared packages (++all, or a name)",
        max_args: 1,
        bang: true,
        plugin_access: PluginAccess::UserOnly,
        needs: Needs::OwnHost,
    },
];

/// One that is neither built in nor offered by the host is known to the plugins of this process
/// alone.
pub(crate) fn needs_of(name: &str) -> Needs {
    let mut builtins = BUILTIN_COMMANDS.iter();
    let builtin = builtins.find(|builtin| builtin.name == name);
    builtin.map_or(Needs::OwnHost, |builtin| builtin.needs)
}

pub struct ParsedCommand {
    pub name: String,
    /// Already trimmed, so empty means no args and handlers never re-check
    /// whitespace.
    pub args: String,
    pub bang: bool,
}

impl ParsedCommand {
    /// The line that runs this command again, whatever row was picked to run
    /// it: a full name always beats the palette's fuzzy matches.
    pub fn line(&self) -> String {
        let bang = if self.bang { "!" } else { "" };
        format!("{}{bang} {}", self.name, self.args)
            .trim_end()
            .to_owned()
    }
}

pub enum CommandAction {
    Consumed,
    Execute(ParsedCommand),
    Complete(String),
    Passthrough,
}

#[derive(Clone)]
enum CommandType {
    Builtin(&'static BuiltinCommand),
    /// Of the host of the session, which runs it.
    Offered(usize),
}

struct CommandItem {
    name: String,
    max_args: usize,
    command_type: CommandType,
}

impl CommandItem {
    /// A line with more words behind the name is a prompt for the model.
    fn takes(&self, arg_count: usize) -> bool {
        arg_count <= self.max_args
    }
}

/// Hosts name a command without the slash.
fn slash_name(command: &CommandInfo) -> String {
    format!("{COMMAND_PREFIX}{}", command.name)
}

fn is_named(command: &CommandInfo, slash_name: &str) -> bool {
    let name = slash_name.strip_prefix(COMMAND_PREFIX);
    name.is_some_and(|name| command.name.eq_ignore_ascii_case(name))
}

fn max_args(command: &CommandInfo) -> usize {
    command.max_args.map_or(usize::MAX, |max| max as usize)
}

struct Match {
    name: String,
    command_type: CommandType,
    indices: Vec<u32>,
}

/// Every public method takes the input and catches up with it first. Lots of
/// paths change the text without a keypress (a chat switch, `$EDITOR`, history
/// recall). If each had to tell the palette, one would forget sooner or later,
/// and `Enter` would run a command the box no longer shows.
pub struct CommandPalette {
    /// `Esc` closes the list but leaves this alone, so the palette stays shut
    /// until the text changes.
    synced_version: Option<u64>,
    tracking_query: bool,
    selected: usize,
    scroll_offset: usize,
    filtered: Vec<Match>,
    /// What the host of the session runs, see [`Self::offer`].
    offered: Vec<CommandInfo>,
    /// The commands of plugins in this process, with what each reaches, for a plugin that runs
    /// one of another. Nobody else needs to know more than the host offers.
    lua_reader: LuaCommandReader,
    nucleo: Nucleo<CommandItem>,
    matcher: Matcher,
    current_arg_count: usize,
    current_bang: bool,
}

impl CommandPalette {
    pub fn new(lua_reader: LuaCommandReader) -> Self {
        Self {
            synced_version: None,
            tracking_query: false,
            selected: 0,
            scroll_offset: 0,
            filtered: Vec::new(),
            offered: Vec::new(),
            lua_reader,
            nucleo: Self::build_nucleo(&[]),
            matcher: Matcher::new(Config::DEFAULT),
            current_arg_count: 0,
            current_bang: false,
        }
    }

    /// Every command the palette knows, in display order. Matching and name
    /// lookup both read it.
    fn items(offered: &[CommandInfo]) -> impl Iterator<Item = CommandItem> {
        let builtins = BUILTIN_COMMANDS.iter().map(|cmd| CommandItem {
            name: cmd.name.to_string(),
            max_args: cmd.max_args,
            command_type: CommandType::Builtin(cmd),
        });
        let offered = offered.iter().enumerate().map(|(i, cmd)| CommandItem {
            name: slash_name(cmd),
            max_args: max_args(cmd),
            command_type: CommandType::Offered(i),
        });
        builtins.chain(offered)
    }

    fn build_nucleo(offered: &[CommandInfo]) -> Nucleo<CommandItem> {
        let nucleo = Nucleo::new(Config::DEFAULT, Arc::new(|| {}), None, 1);
        let injector = nucleo.injector();

        for item in Self::items(offered) {
            injector.push(item, |item, cols| {
                cols[0] = Utf32String::from(item.name.as_str());
            });
        }

        nucleo
    }

    pub fn handle_key(&mut self, key: KeyEvent, input: &TextBuffer) -> CommandAction {
        if !self.is_active(input) {
            return CommandAction::Passthrough;
        }
        match key.code {
            KeyCode::Up => {
                self.move_up();
                CommandAction::Consumed
            }
            KeyCode::Down => {
                self.move_down();
                CommandAction::Consumed
            }
            KeyCode::Esc => {
                self.close();
                CommandAction::Consumed
            }
            KeyCode::Enter => match self.confirm(input.value()) {
                Some(cmd) => {
                    self.close();
                    CommandAction::Execute(cmd)
                }
                None => CommandAction::Consumed,
            },
            KeyCode::Tab => {
                if let Some(item) = self.filtered.get(self.selected) {
                    let mut text = item.name.clone();
                    if self.current_bang {
                        text.push('!');
                    }
                    if self.item_has_args(item) {
                        text.push(' ');
                    }
                    CommandAction::Complete(text)
                } else {
                    CommandAction::Consumed
                }
            }
            _ => CommandAction::Passthrough,
        }
    }

    /// The command Enter would run on {input}, looked up before it does.
    pub fn enter_target(&mut self, input: &TextBuffer) -> Option<String> {
        if !self.is_active(input) {
            return None;
        }
        self.filtered.get(self.selected).map(|m| m.name.clone())
    }

    pub fn is_active(&mut self, input: &TextBuffer) -> bool {
        self.follow(input);
        self.is_open()
    }

    fn is_open(&self) -> bool {
        !self.filtered.is_empty()
    }

    /// The commands the host of the session runs. One a built-in has the name of is that
    /// one's.
    pub fn offer(&mut self, commands: &[CommandInfo], input: &TextBuffer) {
        let is_builtin = |command: &&CommandInfo| {
            let mut builtins = BUILTIN_COMMANDS.iter();
            builtins.any(|builtin| is_named(command, builtin.name))
        };
        let offered: Vec<_> = commands
            .iter()
            .filter(|command| !is_builtin(command))
            .cloned()
            .collect();
        if offered != self.offered {
            self.offered = offered;
            self.rebuild(input);
        }
    }

    pub fn offered(&self, name: &str) -> Option<&CommandInfo> {
        self.offered.iter().find(|command| is_named(command, name))
    }

    /// Whether the host of the session expands `name` in the prompt that leads with it.
    pub fn is_expanded(&self, name: &str) -> bool {
        self.offered(name).is_some_and(|command| !command.plugin)
    }

    /// Whether `line` runs a command of a plugin, also with the palette closed over it.
    pub fn is_host_command(&self, line: &str) -> bool {
        let mut words = line.split_whitespace();
        let item = words.next().and_then(|name| self.find_item(name));
        item.is_some_and(|item| {
            matches!(item.command_type, CommandType::Offered(i) if self.offered[i].plugin)
                && item.takes(words.count())
        })
    }

    fn rebuild(&mut self, input: &TextBuffer) {
        self.nucleo = Self::build_nucleo(&self.offered);
        if !self.tracking_query {
            return;
        }
        let selected = self.filtered.get(self.selected).map(|m| m.name.clone());
        self.sync(input.value());
        if let Some(name) = selected
            && let Some(index) = self.filtered.iter().position(|m| m.name == name)
        {
            self.selected = index;
        }
    }

    /// The box keeps one buffer for life and its version only climbs, so a
    /// version we have seen means text we already matched.
    fn follow(&mut self, input: &TextBuffer) {
        let version = input.version();
        if self.synced_version.replace(version) != Some(version) {
            self.sync(input.value());
        }
    }

    fn sync(&mut self, input: &str) {
        let Some(stripped) = sent_text(input).strip_prefix(COMMAND_PREFIX) else {
            self.close();
            return;
        };
        self.tracking_query = true;

        let parts: Vec<&str> = stripped.split_whitespace().collect();
        let raw_word = parts.first().copied().unwrap_or(stripped);
        let (cmd_word, bang) = raw_word
            .strip_suffix('!')
            .map_or((raw_word, false), |word| (word, true));
        self.current_bang = bang;
        // Read off the trimmed text, so a space after the last word is no
        // argument yet and the palette stays on the command Enter would run.
        self.current_arg_count = parts.len().saturating_sub(1);

        self.nucleo.pattern.reparse(
            0,
            cmd_word,
            CaseMatching::Ignore,
            Normalization::Smart,
            false,
        );

        self.tick();

        let typed = format!("/{cmd_word}");
        match self
            .filtered
            .iter()
            .position(|item| item.name.eq_ignore_ascii_case(&typed))
        {
            // A full name beats any fuzzy neighbor, so `/model` cannot run
            // `/models`.
            Some(index) => {
                let exact = self.filtered.remove(index);
                self.filtered.insert(0, exact);
                self.selected = 0;
            }
            // The command exists but this input ruled it out: too many args, or
            // a bang it does not read. Its fuzzy neighbors are still here and
            // Enter would run one, so `/cd a b` would launch `/packupdate`.
            None if self.find_item(&typed).is_some() => self.filtered.clear(),
            None => {}
        }
    }

    fn tick(&mut self) {
        loop {
            let status = self.nucleo.tick(TICK_TIMEOUT_MS);
            if status.changed {
                self.refresh_matches();
            }
            if !status.running {
                break;
            }
        }
    }

    fn refresh_matches(&mut self) {
        let snapshot = self.nucleo.snapshot();
        let pattern = snapshot.pattern();
        let has_pattern = !pattern.column_pattern(0).atoms.is_empty();

        self.filtered.clear();
        let count = snapshot.matched_item_count();
        for item in snapshot.matched_items(0..count) {
            let cmd_item = &item.data;
            let col = &item.matcher_columns[0];

            if !cmd_item.takes(self.current_arg_count) {
                continue;
            }
            if self.current_bang
                && !matches!(cmd_item.command_type, CommandType::Builtin(command) if command.bang)
            {
                continue;
            }

            let indices = if has_pattern {
                let mut indices_buf = vec![];
                pattern.column_pattern(0).indices(
                    col.slice(..),
                    &mut self.matcher,
                    &mut indices_buf,
                );
                indices_buf
            } else {
                Vec::new()
            };

            self.filtered.push(Match {
                name: cmd_item.name.clone(),
                command_type: cmd_item.command_type.clone(),
                indices,
            });
        }

        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
    }

    pub fn close(&mut self) {
        self.tracking_query = false;
        self.filtered.clear();
        self.scroll_offset = 0;
        self.current_arg_count = 0;
        self.current_bang = false;
    }

    fn ensure_visible(&mut self, visible: usize) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + visible {
            self.scroll_offset = self.selected + 1 - visible;
        }
        // A filter that shrinks the list can leave the offset deep in empty
        // space, where the selection alone would pin a one-row window.
        self.scroll_offset = self
            .scroll_offset
            .min(self.filtered.len().saturating_sub(visible));
    }

    fn move_up(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.filtered.len() - 1
        } else {
            self.selected - 1
        };
    }

    fn move_down(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = if self.selected == self.filtered.len() - 1 {
            0
        } else {
            self.selected + 1
        };
    }

    fn item_has_args(&self, m: &Match) -> bool {
        match m.command_type {
            CommandType::Builtin(cmd) => cmd.max_args > 0,
            CommandType::Offered(i) => max_args(&self.offered[i]) > 0,
        }
    }

    fn item_description(&self, m: &Match) -> &str {
        match m.command_type {
            CommandType::Builtin(cmd) => cmd.description,
            CommandType::Offered(i) => &self.offered[i].description,
        }
    }

    fn confirm(&self, input: &str) -> Option<ParsedCommand> {
        let item = self.filtered.get(self.selected)?;
        let name = item.name.clone();
        let args = sent_text(input)
            .strip_prefix('/')
            .and_then(|s| s.trim_start().split_once(char::is_whitespace))
            .map(|(_, a)| a.trim())
            .unwrap_or("");
        Some(ParsedCommand {
            name,
            args: args.to_string(),
            bang: self.current_bang,
        })
    }

    /// Exact name lookup, case-insensitive like typing, but never fuzzy: an
    /// alias names one command on purpose, and a typo should report itself
    /// instead of running the closest neighbor.
    fn find_item(&self, name: &str) -> Option<CommandItem> {
        Self::items(&self.offered).find(|item| item.name.eq_ignore_ascii_case(name))
    }

    /// Hands back the registered spelling, because that is the only one
    /// [`crate::app::App`] dispatches on. `Err` goes back to the plugin as is.
    ///
    /// A plugin can run a command right behind its registration, ahead of the word of the
    /// host, so those of this process are read where plugins register them.
    pub fn resolve_for_plugin(&self, name: &str, caller: &PluginReach) -> Result<String, String> {
        let item = self.find_item(name);
        let access = match item.as_ref().map(|item| &item.command_type) {
            Some(CommandType::Builtin(command)) => Some(command.plugin_access),
            Some(CommandType::Offered(i)) if !self.offered[*i].plugin => Some(SUBMITS_PROMPT),
            _ => None,
        };
        let command = self.find_lua_command(name).filter(|_| access.is_none());
        let (name, refusal) = match (command, item) {
            (Some(LuaCommandInfo { name, reach, .. }), _) => {
                let missing = caller.first_missing(&reach);
                let refusal = missing.map(|missing| missing.refusal(&name));
                (name.to_string(), refusal)
            }
            (None, Some(CommandItem { name, .. })) => {
                let refusal = access.unwrap_or(SUBMITS_PROMPT).refusal(&name, caller);
                (name, refusal)
            }
            (None, None) => return Err(format!("unknown command '{name}'")),
        };
        refusal.map_or(Ok(name), Err)
    }

    pub fn find_lua_command(&self, name: &str) -> Option<LuaCommandInfo> {
        let known = self.lua_reader.load();
        let mut commands = known.commands.iter();
        let command = commands.find(|command| command.name.eq_ignore_ascii_case(name));
        command.cloned()
    }

    pub fn view(
        &mut self,
        frame: &mut Frame,
        input_area: Rect,
        input: &TextBuffer,
    ) -> Option<Rect> {
        self.follow(input);
        self.render(frame, input_area)
    }

    fn render(&mut self, frame: &mut Frame, input_area: Rect) -> Option<Rect> {
        if !self.is_open() {
            return None;
        }

        let popup_height = (self.filtered.len() as u16).min(input_area.y);
        if popup_height == 0 {
            return None;
        }
        self.ensure_visible(popup_height as usize);
        let start = self.scroll_offset;
        let filtered = &self.filtered;
        let end = (start + popup_height as usize).min(filtered.len());

        const GAP: usize = 2;
        let max_name = filtered
            .iter()
            .map(|item| item.name.len())
            .max()
            .unwrap_or(0);
        let max_desc = filtered
            .iter()
            .map(|item| self.item_description(item).len())
            .max()
            .unwrap_or(0);
        const PAD: usize = 1;
        let popup_width = (PAD + max_name + GAP + max_desc + PAD) as u16;

        let popup = Rect {
            x: input_area.x,
            y: input_area.y.saturating_sub(popup_height),
            width: popup_width.min(input_area.width),
            height: popup_height,
        };

        let t = theme::current();
        let lines: Vec<Line> = filtered[start..end]
            .iter()
            .enumerate()
            .map(|(row, m)| {
                let i = start + row;
                let name = &m.name;
                let desc = self.item_description(m);
                let selected = i == self.selected;
                let name_pad = max_name - name.len() + GAP;

                if selected {
                    let s = t.item_selected;
                    let highlighted_name =
                        highlighted_spans(name, &m.indices, s, t.item_match_selected);
                    let mut spans = vec![Span::styled(" ".repeat(PAD), s)];
                    spans.extend(highlighted_name);
                    spans.push(Span::styled(" ".repeat(name_pad), s));
                    spans.push(Span::styled(desc, s));
                    spans.push(Span::styled(" ".repeat(PAD), s));
                    Line::from(spans)
                } else {
                    let highlighted_name =
                        highlighted_spans(name, &m.indices, t.item, t.item_match);
                    let mut spans = vec![Span::raw(" ".repeat(PAD))];
                    spans.extend(highlighted_name);
                    spans.push(Span::raw(" ".repeat(name_pad)));
                    spans.push(Span::styled(desc, t.item_desc));
                    spans.push(Span::raw(" ".repeat(PAD)));
                    Line::from(spans)
                }
            })
            .collect();

        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(lines).style(Style::new().bg(t.background)),
            popup,
        );

        Some(popup)
    }
}

fn highlighted_spans<'a>(
    text: &str,
    indices: &[u32],
    base: Style,
    highlight: Style,
) -> Vec<Span<'a>> {
    if indices.is_empty() {
        return vec![Span::styled(text.to_string(), base)];
    }

    let mut spans = Vec::new();
    let mut in_match = false;
    let mut run = String::new();

    for (i, ch) in text.chars().enumerate() {
        let is_match = indices.binary_search(&(i as u32)).is_ok();
        if is_match != in_match && !run.is_empty() {
            spans.push(Span::styled(
                mem::take(&mut run),
                if in_match { highlight } else { base },
            ));
        }
        in_match = is_match;
        run.push(ch);
    }

    if !run.is_empty() {
        spans.push(Span::styled(run, if in_match { highlight } else { base }));
    }

    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::key;
    use maki_agent::command::COMPACT_NAME;
    use maki_lua::PluginPermissions;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::{Color, Modifier};
    use std::slice::from_ref;
    use test_case::test_case;

    const REVIEW: &str = "/project:review";
    const FIX: &str = "/user:fix";
    const MCP_REVIEW: &str = "/myserver:code-review";
    const MCP_SUMMARY: &str = "/myserver:summarize";
    const MEMORY: &str = "/memory";
    const RENAME: &str = "/rename";
    const NEWS: &str = "/deploy";
    const THINKING: &str = "/thinking";
    const ANY: Option<u32> = None;
    const NO_ARGS: Option<u32> = Some(0);

    fn command(slash_name: &str, max_args: Option<u32>, plugin: bool) -> CommandInfo {
        CommandInfo {
            name: slash_name.trim_start_matches('/').to_owned(),
            description: "d".into(),
            hint: None,
            max_args,
            plugin,
        }
    }

    /// A command from a file, a prompt of an MCP server and a command of a plugin, each with
    /// arguments and without.
    fn hosted() -> Vec<CommandInfo> {
        vec![
            command(REVIEW, ANY, false),
            command(FIX, NO_ARGS, false),
            command(MCP_REVIEW, ANY, false),
            command(MCP_SUMMARY, NO_ARGS, false),
            command(RENAME, ANY, true),
            command(MEMORY, NO_ARGS, true),
            command(THINKING, Some(1), true),
        ]
    }

    fn synced_with(input: &str, commands: &[CommandInfo]) -> CommandPalette {
        let mut p = CommandPalette::new(LuaCommandReader::empty());
        p.offer(commands, &TextBuffer::new(String::new()));
        p.sync(input);
        p
    }

    fn synced(input: &str) -> CommandPalette {
        synced_with(input, &[])
    }

    fn names(p: &CommandPalette) -> Vec<&str> {
        p.filtered.iter().map(|item| item.name.as_str()).collect()
    }

    /// A builtin is open to plugins only when it neither reads nor changes a
    /// session's content or settings: it opens host UI the user then drives,
    /// or acts on the process. A new builtin lands outside this list, so
    /// opening one is a decision someone writes down here, never a default.
    const OPEN_TO_PLUGINS: &[&str] = &[
        "/help", "/usage", "/queue", "/theme", "/mcp", "/login", "/exit", "/reload",
    ];

    #[test]
    fn only_commands_that_never_touch_a_session_are_open_to_plugins() {
        let open: Vec<&str> = BUILTIN_COMMANDS
            .iter()
            .filter(|cmd| cmd.plugin_access == PluginAccess::Open)
            .map(|cmd| cmd.name)
            .collect();
        assert_eq!(open, OPEN_TO_PLUGINS);
    }

    #[test]
    fn a_slash_shows_the_builtins_and_what_the_host_offers() {
        let builtins = synced("/").filtered.len();
        assert!(builtins > 0);
        let shown = synced_with("/", &hosted());
        let offered: Vec<String> = hosted().iter().map(slash_name).collect();
        assert_eq!(names(&shown)[builtins..], offered);
    }

    /// The host lists `/compact` for clients without built-ins.
    #[test]
    fn a_builtin_is_there_once() {
        let compact = command(COMPACT_NAME, ANY, false);
        let p = synced_with("/", &[compact]);
        assert_eq!(p.filtered.len(), synced("/").filtered.len());
        assert!(!p.is_expanded("/compact"));
    }

    #[test]
    fn close_deactivates() {
        let mut p = synced("/");
        p.close();
        assert!(!p.is_open());
    }

    #[test_case("/mp", true ; "compact_substring")]
    #[test_case("/ew", true ; "lowercase_substring")]
    #[test_case("/EW", true ; "uppercase_substring")]
    #[test_case("/zzz", false ; "no_match")]
    fn filter_by_substring(input: &str, expect_active: bool) {
        let p = synced(input);
        assert_eq!(p.is_open(), expect_active);
    }

    #[test_case("/review", &[REVIEW, MCP_REVIEW] ; "of_a_file_and_a_server")]
    #[test_case("/memo", &[MEMORY] ; "of_a_plugin")]
    fn an_offered_command_is_found_by_a_part_of_its_name(input: &str, expected: &[&str]) {
        let p = synced_with(input, &hosted());
        let mut found = names(&p);
        found.retain(|name| hosted().iter().any(|command| is_named(command, name)));
        found.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(found, expected);
    }

    #[test]
    fn navigation_wraps() {
        let mut p = synced("/");
        p.move_up();
        assert_eq!(p.selected, p.filtered.len() - 1);
        p.move_down();
        assert_eq!(p.selected, 0);
    }

    #[test]
    fn confirm_when_inactive_returns_none() {
        let p = CommandPalette::new(LuaCommandReader::empty());
        assert!(p.confirm("").is_none());
    }

    #[test]
    fn sync_clamps_selected() {
        let mut p = synced("/");
        p.selected = 100;
        p.sync("/");
        assert_eq!(p.selected, p.filtered.len() - 1);
    }

    #[test]
    fn sync_filters_on_first_word_only() {
        let p = synced("/cd ~/foo");
        assert!(p.is_open());
        assert_eq!(p.filtered[0].name, "/cd");
    }

    #[test_case("/help ", true      ; "zero_arg_help_with_space")]
    #[test_case(" /help", true      ; "zero_arg_help_after_a_space")]
    #[test_case("/help me", false   ; "zero_arg_help_with_an_arg")]
    #[test_case("/compact ", true   ; "compact_stays_active_with_space")]
    #[test_case("/cd ", true        ; "one_arg_cmd_with_space")]
    #[test_case("/cd ~/foo", true   ; "one_arg_cmd_mid_arg")]
    #[test_case("/cd  ~/foo", true  ; "one_arg_cmd_double_space")]
    #[test_case("/cd ~/foo ", true  ; "one_arg_cmd_second_space")]
    #[test_case("/cd ~/foo bar", false ; "one_arg_cmd_two_args")]
    #[test_case("/btw hello world", true ; "btw_stays_active_with_many_args")]
    fn sync_respects_nargs(input: &str, expect_active: bool) {
        let p = synced(input);
        assert_eq!(p.is_open(), expect_active);
    }

    #[test_case("/project:review some args", true ; "a_file_with_arguments")]
    #[test_case("/user:fix now", false ; "a_file_without")]
    #[test_case("/myserver:code-review some diff", true ; "a_prompt_with_arguments")]
    #[test_case("/myserver:summarize now", false ; "a_prompt_without")]
    #[test_case("/rename", true ; "a_plugin_alone")]
    #[test_case("/rename my title", true ; "a_plugin_with_arguments")]
    #[test_case("/memory ", true ; "a_plugin_with_a_space_behind")]
    #[test_case("/memory is confusing", false ; "a_plugin_without")]
    #[test_case("/thinking high", true ; "a_plugin_with_its_one_argument")]
    #[test_case("/thinking hard about it", false ; "a_plugin_with_more_than_it_takes")]
    fn an_offered_command_shows_while_it_takes_what_is_typed(input: &str, shown: bool) {
        assert_eq!(synced_with(input, &hosted()).is_open(), shown);
    }

    #[test_case(" /Thinking  high ", true ; "as_many_as_it_takes")]
    #[test_case("/thinking hard about it", false ; "more_than_it_takes")]
    #[test_case("/rename my new title", true ; "any_number")]
    #[test_case("/project:review", false ; "one_the_host_expands")]
    #[test_case("/help", false ; "a_builtin")]
    #[test_case("", false ; "nothing")]
    fn a_line_runs_a_command_of_a_plugin_with_the_palette_closed(line: &str, runs: bool) {
        let mut p = synced_with(line, &hosted());
        p.close();
        assert_eq!(p.is_host_command(line), runs);
    }

    #[test_case("/cd", "/cd", ""              ; "no_args")]
    #[test_case("/cd ~/foo", "/cd", "~/foo"   ; "with_args")]
    #[test_case("/CD ~/foo", "/cd", "~/foo"   ; "case_insensitive")]
    #[test_case("/compact ", "/compact", ""   ; "whitespace_only_args_are_empty")]
    #[test_case("/cmp", "/compact", ""    ; "fuzzy-match-1")]
    #[test_case("/cpt", "/compact", ""    ; "fuzzy-match-2")]
    #[test_case("/btw hello world", "/btw", "hello world" ; "btw_multi_word")]
    fn confirm_parses_args(input: &str, expected_name: &str, expected_args: &str) {
        let cmd = synced(input).confirm(input).unwrap();
        assert_eq!(cmd.name, expected_name);
        assert_eq!(cmd.args, expected_args);
    }

    #[test_case(REVIEW, "some-file.rs", true ; "from_a_file")]
    #[test_case(MCP_REVIEW, "my-diff-content", true ; "a_prompt_of_a_server")]
    #[test_case(RENAME, "my new title", false ; "of_a_plugin")]
    fn an_offered_command_runs_with_its_arguments(name: &str, args: &str, is_expanded: bool) {
        let input = format!("{name} {args}");
        let p = synced_with(&input, &hosted());
        let cmd = p.confirm(&input).unwrap();
        assert_eq!((cmd.name.as_str(), cmd.args.as_str()), (name, args));
        assert_eq!(p.is_expanded(name), is_expanded);
        assert!(p.offered(name).is_some());
    }

    #[test_case("/cmp", "/compact" ; "compact_fuzzy")]
    #[test_case("/new", "/new" ; "new_exact")]
    #[test_case("/thm", "/theme" ; "theme_fuzzy")]
    fn nucleo_highlights_matching_indices(input: &str, expected_cmd: &str) {
        let p = synced(input);
        assert!(p.is_open(), "Input '{}' should activate palette", input);
        // Find the expected match
        let matched = p
            .filtered
            .iter()
            .find(|m| m.name == expected_cmd)
            .unwrap_or_else(|| panic!("Should find {} for input {}", expected_cmd, input));
        // Should have some highlight indices
        assert!(
            !matched.indices.is_empty(),
            "Match should have highlight indices"
        );
    }

    #[test]
    fn packupdate_bang_reaches_the_builtin_handler() {
        let input = "/packupdate! ++lockfile demo";
        let command = synced(input).confirm(input).unwrap();
        assert_eq!(command.name, "/packupdate");
        assert_eq!(command.args, "++lockfile demo");
        assert!(command.bang);
    }

    #[test]
    fn exact_match_ranks_first_without_hiding_fuzzy_matches() {
        let mut palette = synced_with("/model", &[command("/models", NO_ARGS, true)]);

        assert_eq!(palette.filtered[0].name, "/model");
        assert!(palette.filtered.iter().any(|item| item.name == "/models"));
        palette.move_down();
        assert_eq!(palette.confirm("/model").unwrap().name, "/models");
    }

    /// A full name the input rules out empties the palette instead of leaving
    /// its fuzzy neighbors, which Enter would then run.
    #[test_case("/packdel! demo", true ; "bang_on_a_command_that_reads_one")]
    #[test_case("/reload!", true        ; "bang_on_reload")]
    #[test_case("/exit!", false        ; "bang_on_a_command_that_ignores_it")]
    #[test_case("/cd one two", false   ; "more_args_than_the_command_takes")]
    fn bang_and_arg_count_decide_what_the_palette_offers(input: &str, active: bool) {
        assert_eq!(synced(input).is_open(), active);
    }

    #[test]
    fn a_new_offer_takes_the_place_of_the_last_one() {
        let mut p = synced_with("/", &hosted());
        let input = TextBuffer::new("/".into());
        p.offer(&[command(NEWS, NO_ARGS, true)], &input);
        assert!(names(&p).contains(&NEWS));
        assert!(p.offered(MEMORY).is_none() && !names(&p).contains(&MEMORY));
    }

    #[test]
    fn unmatched_search_picks_up_an_offer_until_dismissed() {
        let mut p = synced("");
        let input = TextBuffer::new(NEWS.into());
        assert!(!p.is_active(&input));

        p.offer(&[command(NEWS, NO_ARGS, true)], &input);
        assert_eq!(p.enter_target(&input).as_deref(), Some(NEWS));

        p.handle_key(key(KeyCode::Esc), &input);
        p.offer(&hosted(), &input);
        assert!(!p.is_active(&input));
    }

    #[test]
    fn an_offer_above_the_selected_command_keeps_it_highlighted() {
        let memory = command(MEMORY, NO_ARGS, true);
        let mut p = synced_with("", from_ref(&memory));
        let input = TextBuffer::new("/".into());
        p.handle_key(key(KeyCode::Up), &input);
        assert_eq!(p.enter_target(&input).as_deref(), Some(MEMORY));

        p.offer(&[command(REVIEW, ANY, false), memory], &input);
        assert_eq!(p.enter_target(&input).as_deref(), Some(MEMORY));
    }

    fn registered(name: &str, reach: PluginPermissions) -> LuaCommandReader {
        LuaCommandReader::from_commands(vec![LuaCommandInfo {
            name: name.into(),
            description: "d".into(),
            plugin: "p".into(),
            reach: PluginReach::new(reach),
            max_args: 0,
        }])
    }

    /// The word of the host comes a moment later, and `init.lua` runs what it registered.
    #[test]
    fn a_plugin_runs_a_command_the_host_has_yet_to_offer() {
        let p = CommandPalette::new(registered(NEWS, PluginPermissions::denied()));
        let caller = PluginReach::new(PluginPermissions::denied());
        assert_eq!(p.resolve_for_plugin(NEWS, &caller), Ok(NEWS.to_owned()));
        assert!(p.resolve_for_plugin(MEMORY, &caller).is_err());
    }

    /// It gets the command that Enter would run under that name.
    #[test]
    fn a_plugin_is_held_to_what_the_name_runs() {
        let mut p = CommandPalette::new(registered(REVIEW, PluginPermissions::denied()));
        p.offer(&hosted(), &TextBuffer::new(String::new()));
        let caller = PluginReach::new(PluginPermissions::denied());
        assert_eq!(
            p.resolve_for_plugin(REVIEW, &caller).err(),
            SUBMITS_PROMPT.refusal(REVIEW, &caller)
        );
    }

    #[test]
    fn reads_follow_the_buffer_and_esc_holds_until_it_changes() {
        let mut p = synced("");
        let mut input = TextBuffer::new("/he".into());
        assert!(p.is_active(&input));

        p.handle_key(key(KeyCode::Esc), &input);
        assert!(!p.is_active(&input));

        input.set_value("/hel");
        assert!(p.is_active(&input));

        input.set_value("hello");
        assert!(!p.is_active(&input));
    }

    fn many(n: usize) -> Vec<CommandInfo> {
        let nth = |i| command(&format!("/user:cmd{i:02}"), NO_ARGS, false);
        (0..n).map(nth).collect()
    }

    fn render_rows(p: &mut CommandPalette, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let input_area = Rect::new(0, height - 1, width, 1);
        terminal
            .draw(|frame| {
                p.render(frame, input_area);
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let area = buffer.area();
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn view_scrolls_to_keep_the_selection_on_screen() {
        let mut p = synced_with("/", &many(30));
        let last = p.filtered.len() - 1;
        p.selected = last;
        let last_name = p.filtered[last].name.clone();
        let first_name = p.filtered[0].name.clone();

        let text = render_rows(&mut p, 60, 10);
        assert!(
            text.contains(&last_name),
            "selected item off screen:\n{text}"
        );
        assert!(
            !text.contains(&first_name),
            "window did not scroll:\n{text}"
        );

        p.selected = 0;
        let text = render_rows(&mut p, 60, 10);
        assert!(
            text.contains(&first_name),
            "scroll did not return to top:\n{text}"
        );
    }

    #[test]
    fn view_keeps_the_window_when_selection_is_already_visible() {
        let mut p = synced_with("/", &many(30));
        p.selected = 5;
        let first_name = p.filtered[0].name.clone();
        let text = render_rows(&mut p, 60, 10);
        assert!(
            text.contains(&first_name),
            "window scrolled for no reason:\n{text}"
        );
    }

    #[test]
    fn view_clamps_the_window_after_the_list_shrinks() {
        let mut p = synced_with("/", &many(30));
        p.selected = p.filtered.len() - 1;
        render_rows(&mut p, 60, 10);

        p.sync("/cmd0");
        let first_name = p.filtered[0].name.clone();
        let text = render_rows(&mut p, 60, 20);
        assert!(
            text.contains(&first_name),
            "window stayed scrolled after the filter shrank the list:\n{text}"
        );
    }

    #[test]
    fn match_highlight_marks_only_the_matched_runs() {
        let base = Style::new().fg(Color::Black).bg(Color::Yellow);
        let highlight = base.add_modifier(Modifier::UNDERLINED);

        let spans = highlighted_spans("abcd", &[1, 2], base, highlight);

        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].content.as_ref(), "a");
        assert_eq!(spans[1].content.as_ref(), "bc");
        assert_eq!(spans[2].content.as_ref(), "d");
        assert_eq!(spans[0].style, base);
        assert_eq!(spans[1].style, highlight, "match keeps the selection bg");
        assert_eq!(spans[2].style, base);
    }

    impl CommandPalette {
        /// `sync` always leaves a row picked, so a test that wants an Enter the
        /// palette swallows has to catch up with {input} and take the pick away
        /// by hand.
        pub(crate) fn unselect(&mut self, input: &TextBuffer) {
            self.follow(input);
            self.selected = self.filtered.len();
        }
    }
}
