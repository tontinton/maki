use std::env;
use std::path::PathBuf;

use maki_lua::{
    BuiltinAction, CommandCaller, LuaCommandInfo, PackCommand, PackPreparation, PluginReach,
};
use maki_protocol::{ConfigChange, TerminalProgram};
use maki_storage::input_history::InputHistory;
use maki_storage::paths;

use super::{
    App, BTW_USAGE_MSG, COMMAND_DEPTH_MSG, EXIT_COMMAND, FAST_OFF_MSG, FAST_ON_MSG,
    FAST_PENDING_MSG, MAX_COMMAND_DEPTH, QueuedMessage, WORKFLOW_OFF_MSG, WORKFLOW_ON_MSG,
    YOLO_OFF_MSG, YOLO_ON_MSG,
};
use crate::agent::shared_queue::mint_key;
use crate::components::command::{ParsedCommand, USER_ONLY_SUFFIX, needs_of};
use crate::components::permissions_picker::PermissionsPickerAction;
use crate::components::{Action, ExitRequest, Needs, Status};

/// The user typed the command or picked it from the list. Only this module makes one, so what
/// takes one never happens because a plugin, a tool, a host or a link wants it.
pub struct ByUser(());

#[cfg(test)]
impl ByUser {
    pub(crate) fn in_a_test() -> Self {
        Self(())
    }
}

impl App {
    /// Entry point for `maki.api.run_command`: splits a command line into the
    /// name and args the input bar would hand over, leading slash optional.
    /// `Err` means nothing ran at all, so the Lua caller can say why.
    pub(crate) fn run_cmdline(
        &mut self,
        cmdline: &str,
        depth: u8,
        caller: &PluginReach,
    ) -> Result<Vec<Action>, String> {
        if depth > MAX_COMMAND_DEPTH {
            return Err(COMMAND_DEPTH_MSG.to_string());
        }
        let trimmed = cmdline.trim();
        let (name, args) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let resolved = self
            .command_palette
            .resolve_for_plugin(&format!("/{}", name.trim_start_matches('/')), caller)?;
        let cmd = ParsedCommand {
            name: resolved,
            args: args.trim().to_string(),
            bang: false,
        };
        Ok(self.execute_at(cmd, depth, None))
    }

    /// The user typed or picked it.
    pub(crate) fn execute_command(&mut self, cmd: ParsedCommand) -> Vec<Action> {
        self.execute_at(cmd, 0, Some(ByUser(())))
    }

    /// A plugin pressed Enter on it, or it was not the user alone who wrote it.
    pub(super) fn execute_submitted(&mut self, cmd: ParsedCommand) -> Vec<Action> {
        self.execute_at(cmd, 0, None)
    }

    /// {depth} is the `maki.api.run_command` hop count, 0 for what the user did.
    fn execute_at(
        &mut self,
        cmd: ParsedCommand,
        depth: u8,
        by_user: Option<ByUser>,
    ) -> Vec<Action> {
        let offered = self.command_palette.offered(&cmd.name);
        let is_of_a_plugin = offered.is_some_and(|command| command.plugin);
        let needs = match offered {
            Some(_) => Needs::Session,
            None => needs_of(&cmd.name),
        };
        if !self.meets(needs) {
            return vec![];
        }
        match cmd.name.as_str() {
            "/compact" => {
                let instructions = (!cmd.args.is_empty()).then(|| cmd.args.clone());
                if self.status == Status::Streaming {
                    self.queue_compact(instructions);
                    return vec![];
                }
                self.mark_compacting();
                vec![Action::Compact(instructions)]
            }
            "/help" => self.run_builtin(BuiltinAction::Help),
            "/usage" => {
                self.toggle_prompt(self.usage_modal.is_open(), |app| app.usage_modal.toggle());
                if self.usage_modal.is_open() {
                    self.refresh_usage();
                }
                vec![]
            }
            "/btw" => {
                let question = cmd.args.trim().to_string();
                if question.is_empty() {
                    self.flash(BTW_USAGE_MSG.into());
                    vec![]
                } else {
                    vec![Action::Btw(question)]
                }
            }
            "/new" => self.new_session(),
            "/fork" => self.fork_session(None),
            "/queue" => {
                self.queue.set_focus_at(0, &self.view);
                vec![]
            }
            "/model" => self.run_builtin(BuiltinAction::ModelPicker),
            "/theme" => {
                self.theme_picker.open();
                vec![]
            }
            "/mcp" => {
                self.mcp_picker.open(&self.view);
                vec![]
            }
            "/login" if self.own_host.is_some() => {
                self.login_picker.open(self.storage.clone());
                vec![]
            }
            "/login" => self.step_aside(TerminalProgram::Login, &cmd, by_user),
            "/terminal" => self.step_aside(TerminalProgram::Shell, &cmd, by_user),
            name @ ("/cd" | "/reload" | "/trust") => match (name, self.own_host.clone()) {
                (_, None) => self.run_there(name, &cmd),
                ("/cd", Some(_)) => self.cmd_cd(&cmd.args),
                ("/reload", Some(_)) => self.reload(cmd.bang),
                // Typing `/trust` is the consent, exactly like `maki trust add
                // --yes`, so there is no second question to ask here.
                (_, Some(own)) => self.trust_folder(&own.trust),
            },
            "/yolo" => {
                let on = !self.state.config.yolo;
                self.change(ConfigChange::Yolo { on });
                let msg = if on { YOLO_ON_MSG } else { YOLO_OFF_MSG };
                self.flash(msg.into());
                vec![]
            }
            "/permissions" => self.open_permissions(),
            "/fast" => {
                match self.set_fast(!self.state.fast_intent()) {
                    Ok(()) => self.flash(
                        if self.state.pending_fast() {
                            FAST_PENDING_MSG
                        } else if self.state.fast {
                            FAST_ON_MSG
                        } else {
                            FAST_OFF_MSG
                        }
                        .into(),
                    ),
                    Err(msg) => self.flash(msg),
                }
                vec![]
            }
            "/context" => self.cmd_context(&cmd.args),
            "/workflow" => {
                let on = !self.state.config.workflow;
                self.change(ConfigChange::Workflow { on });
                self.flash(
                    if self.state.config.workflow {
                        WORKFLOW_ON_MSG
                    } else {
                        WORKFLOW_OFF_MSG
                    }
                    .into(),
                );
                vec![]
            }
            EXIT_COMMAND => self.quit(),
            name @ ("/packupdate" | "/packdel") => {
                match PackCommand::parse(name, &cmd.args, cmd.bang) {
                    Ok(command) => vec![Action::PreparePack(command)],
                    Err(message) => {
                        self.flash(message);
                        vec![]
                    }
                }
            }
            // The host expands it, as it does what any other client typed.
            name if self.command_palette.is_expanded(name) => self.submit_or_queue(QueuedMessage {
                text: cmd.line(),
                images: Vec::new(),
            }),
            _ if depth > 0 => {
                self.run_lua_command(cmd, depth);
                vec![]
            }
            _ if is_of_a_plugin => self.run_on_host(cmd.line()),
            _ => vec![],
        }
    }

    fn step_aside(
        &mut self,
        program: TerminalProgram,
        cmd: &ParsedCommand,
        by_user: Option<ByUser>,
    ) -> Vec<Action> {
        if !self.meets(Needs::Session) {
            return vec![];
        }
        match (by_user, self.out_of_reach()) {
            (Some(by_user), None) => return vec![Action::OpenTerminal { program, by_user }],
            (Some(_), Some(away)) => self.flash(away.into()),
            (None, _) => self.flash(format!("{}{USER_ONLY_SUFFIX}", cmd.name)),
        }
        vec![]
    }

    /// The palette has what the host offers, on every tab.
    pub(super) fn offer_commands(&mut self) {
        let buffer = &self.input_box.buffer;
        self.command_palette.offer(&self.view.commands, buffer);
    }

    /// For a plugin of this process. It goes past the host, which takes a command of a tab
    /// for one the user typed: an alias cycle would never end, and a hook pass for the user.
    fn run_lua_command(&self, cmd: ParsedCommand, depth: u8) {
        let Some(command) = self.command_palette.find_lua_command(&cmd.name) else {
            return;
        };
        let LuaCommandInfo { plugin, name, .. } = command;
        let lua = &self.lua_event_handle;
        let Some(client) = self.queue.tab.subscription() else {
            return lua.run_command(plugin, name, cmd.args, depth);
        };
        // Its windows open in this tab.
        let caller = CommandCaller {
            session: self.state.id,
            client: client.0.into(),
            run: mint_key().0.into(),
        };
        lua.run_command_for(caller, plugin, name, cmd.args, depth);
    }

    pub(crate) fn handle_pack_preparation(&mut self, preparation: PackPreparation) -> Vec<Action> {
        match preparation {
            PackPreparation::Complete(report) => {
                self.flash(report.message());
                Vec::new()
            }
            PackPreparation::Ready(plan) => self.quit_with(ExitRequest::Pack(plan)),
            PackPreparation::Review { prompt, plan } => {
                self.open_prompt(|app| app.pack_review.open(prompt, plan));
                Vec::new()
            }
        }
    }

    fn cmd_cd(&mut self, args: &str) -> Vec<Action> {
        let path = if args.is_empty() {
            paths::home().unwrap_or_default()
        } else {
            match args.strip_prefix('~') {
                Some(rest) => {
                    let home = paths::home().unwrap_or_default();
                    if rest.is_empty() {
                        home
                    } else {
                        home.join(rest.trim_start_matches('/'))
                    }
                }
                None => PathBuf::from(args),
            }
        };
        self.save_input_history();
        match env::set_current_dir(&path) {
            Ok(()) => {
                // The process moves first, so what the user types next runs there.
                if let Ok(canonical) = env::current_dir() {
                    let max_entries = self.input_box.history().max_entries();
                    self.input_box.set_history(InputHistory::load(
                        &self.storage,
                        paths::project_root(&canonical),
                        max_entries,
                    ));
                    self.set_cwd(canonical);
                }
                self.flash(format!("cd {}", path.display()))
            }
            Err(e) => self.flash(format!("cd: {e}")),
        }
        vec![]
    }

    /// The rules as the host told them last, and it tells them again if they are not as
    /// they were. To list them changes none.
    pub(super) fn open_permissions(&mut self) -> Vec<Action> {
        let told = self.view.permission_rules.as_ref();
        self.permissions_picker.open(told);
        self.queue.tab.read_permission_rules();
        vec![]
    }

    /// The host takes the rule out for every session that goes by it, and tells the list
    /// without it, or refuses.
    pub(crate) fn handle_permissions_action(
        &mut self,
        action: PermissionsPickerAction,
    ) -> Vec<Action> {
        if let PermissionsPickerAction::Delete(rule) = action {
            self.queue.tab.remove_permission_rule(rule);
        }
        vec![]
    }

    /// `/context` shows the window this chat is using. `/context 50000` caps
    /// this session, and `/context default` (also `auto`, `off`, or `0`) lifts
    /// that cap. `/context model 256000` writes the row for the focused
    /// provider and model, and `/context model default` removes it.
    pub(super) fn cmd_context(&mut self, args: &str) -> Vec<Action> {
        let arg = match *args.split_whitespace().collect::<Vec<_>>() {
            [] => {
                self.flash(self.context_status());
                return vec![];
            }
            // It writes a settings file.
            ["model", ..] if !self.meets(Needs::OwnHost) => return vec![],
            ["model", arg] => return self.cmd_context_model(arg),
            [arg] if arg != "model" => arg,
            _ => {
                self.flash(CONTEXT_USAGE.to_string());
                return vec![];
            }
        };
        let Some(cap) = context_count(arg) else {
            self.flash(format!("context: {CONTEXT_USAGE}, got {arg:?}"));
            return vec![];
        };
        let catalog = self.state.catalog_context_window();
        self.change(ConfigChange::ContextWindow { tokens: cap });
        self.flash(match cap {
            Some(n) if n < catalog => format!("context window: {n} tokens for this session"),
            Some(n) => format!(
                "context window: capped at {n}, the model's own {catalog} is no larger, so it applies"
            ),
            None => format!("context window restored to {catalog}"),
        });
        vec![]
    }

    fn cmd_context_model(&mut self, arg: &str) -> Vec<Action> {
        let Some(window) = context_count(arg) else {
            self.flash(format!("context: {CONTEXT_USAGE}, got {arg:?}"));
            return vec![];
        };
        let spec = self.state.model.spec();
        if let Some(pinned) = maki_config::model_entry(&spec).and_then(|entry| entry.context_window)
        {
            self.flash(format!(
                "context window: init.lua pins {spec} at {pinned}, which beats this"
            ));
            return vec![];
        }
        if let Err(error) = maki_config::providers::set_model_context_window(&spec, window) {
            self.flash(format!("context: {error}"));
            return vec![];
        }
        self.flash(match window {
            Some(n) => format!("context window: {n} tokens for {spec}"),
            None => format!("context window for {spec} follows discovery again"),
        });
        vec![Action::RebuildModel]
    }

    fn context_status(&self) -> String {
        let effective = self.state.model.context_window;
        let spec = self.state.model.spec();
        let catalog = self.state.catalog_context_window();
        match self.state.config.context_window {
            Some(_cap) if effective < catalog => {
                format!("context window: {effective} tokens for this session ({spec} is {catalog})")
            }
            Some(cap) => format!(
                "context window: {catalog} tokens ({spec}; capped at {cap}, which does not lower it)"
            ),
            None => format!("context window: {effective} tokens ({spec})"),
        }
    }
}

const CONTEXT_USAGE: &str =
    "expected a token count, default, or model and a token count or default";

/// `None` lifts. `Err` is a word this command does not take.
fn context_count(arg: &str) -> Option<Option<u32>> {
    match arg {
        "default" | "auto" | "off" | "0" => Some(None),
        other => other.parse::<u32>().ok().filter(|n| *n > 0).map(Some),
    }
}
