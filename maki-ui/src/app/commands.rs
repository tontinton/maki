use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{BuiltinAction, PackCommand, PackPreparation, PluginReach};
use maki_storage::input_history::InputHistory;
use maki_storage::paths;

use super::{
    AGENT_BUSY_MSG, App, BTW_USAGE_MSG, COMMAND_DEPTH_MSG, EXIT_COMMAND, FAST_OFF_MSG, FAST_ON_MSG,
    FAST_PENDING_MSG, MAX_COMMAND_DEPTH, QueuedMessage, UNKNOWN_COMMAND_PREFIX, WORKFLOW_OFF_MSG,
    WORKFLOW_ON_MSG, YOLO_OFF_MSG, YOLO_ON_MSG,
};
use crate::components::command::ParsedCommand;
use crate::components::permissions_picker::{PermissionEntry, PermissionsPickerAction, RuleLayer};
use crate::components::{Action, ExitRequest, Status};
use maki_agent::McpPromptRef;
use maki_config::{PermissionRule, PermissionTarget, RuleOrigin};

const PERMISSION_RULE_GONE_MSG: &str = "Permission rule not found";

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
        Ok(self.execute_command(
            ParsedCommand {
                name: resolved,
                args: args.trim().to_string(),
                bang: false,
            },
            depth,
        ))
    }

    /// {depth} is the `maki.api.run_command` hop count, forwarded to a Lua
    /// handler so an alias cycle keeps counting. 0 when the user typed it.
    pub(super) fn execute_command(&mut self, cmd: ParsedCommand, depth: u8) -> Vec<Action> {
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
                    vec![Action::RefreshUsage]
                } else {
                    vec![]
                }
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
            "/new" => self.start_new_session(cmd.bang),
            "/fork" => self.fork_session(),
            "/queue" => {
                self.queue.set_focus();
                vec![]
            }
            "/model" => self.run_builtin(BuiltinAction::ModelPicker),
            "/theme" => {
                self.theme_picker.open();
                vec![]
            }
            "/mcp" => {
                self.mcp_picker.open();
                vec![]
            }
            "/login" => {
                self.login_picker.open(self.storage.clone());
                vec![]
            }
            "/cd" => self.cmd_cd(&cmd.args),
            "/yolo" => {
                let enabled = self.permissions.toggle_yolo();
                let msg = if enabled { YOLO_ON_MSG } else { YOLO_OFF_MSG };
                self.flash(msg.into());
                vec![]
            }
            "/permissions" => self.open_permissions(),
            "/fast" => {
                match self.set_fast(!self.state.fast_intent()) {
                    Ok(()) => self.flash(
                        if self.state.pending_fast {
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
                self.state.workflow = !self.state.workflow;
                self.flash(
                    if self.state.workflow {
                        WORKFLOW_ON_MSG
                    } else {
                        WORKFLOW_OFF_MSG
                    }
                    .into(),
                );
                vec![]
            }
            EXIT_COMMAND => self.quit(),
            "/reload" => self.reload(cmd.bang),
            // Typing `/trust` is the consent, exactly like `maki trust add
            // --yes`, so there is no second question to ask here.
            "/trust" => self.trust_folder(),
            name @ ("/packupdate" | "/packdel") => {
                match PackCommand::parse(name, &cmd.args, cmd.bang) {
                    Ok(command) => vec![Action::PreparePack(command)],
                    Err(message) => {
                        self.flash(message);
                        vec![]
                    }
                }
            }
            name if name.starts_with("/project:") || name.starts_with("/user:") => {
                self.execute_custom_command(name, &cmd.args)
            }
            name if self.command_palette.find_mcp_prompt(name).is_some() => {
                self.execute_mcp_prompt(name, &cmd.args)
            }
            name if self.command_palette.find_lua_command(name).is_some() => {
                self.run_lua_command(name, cmd.args, depth);
                vec![]
            }
            name if self.command_palette.find_mcp_skill(name).is_some() => {
                self.execute_mcp_skill(name, &cmd.args)
            }
            _ => vec![],
        }
    }

    fn run_lua_command(&self, name: &str, args: String, depth: u8) {
        let Some(lua_cmd) = self.command_palette.find_lua_command(name) else {
            return;
        };
        self.lua_event_handle.run_command(
            Arc::clone(&lua_cmd.plugin),
            Arc::clone(&lua_cmd.name),
            args,
            depth,
        );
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

    fn execute_mcp_prompt(&mut self, name: &str, args: &str) -> Vec<Action> {
        let resolved = self
            .command_palette
            .find_mcp_prompt(name)
            .unwrap()
            .resolve(args);
        let prompt_ref = match resolved {
            Ok(prompt_ref) => prompt_ref,
            Err(usage) => {
                self.flash(usage);
                return vec![];
            }
        };
        let display_text = if args.trim().is_empty() {
            name.to_string()
        } else {
            format!("{name} {args}")
        };
        let mut input = self.build_agent_input(&QueuedMessage {
            text: display_text.clone(),
            images: Vec::new(),
        });
        input.prompt = Some(Box::new(prompt_ref));

        if self.status == Status::Streaming {
            self.flash(AGENT_BUSY_MSG.into());
            vec![]
        } else {
            self.start_run(input, display_text)
        }
    }

    fn execute_mcp_skill(&mut self, name: &str, args: &str) -> Vec<Action> {
        let Some(skill) = self.command_palette.find_mcp_skill(name).cloned() else {
            self.flash(format!("{UNKNOWN_COMMAND_PREFIX} {name}"));
            return vec![];
        };
        let display_text = if args.trim().is_empty() {
            name.to_string()
        } else {
            format!("{name} {args}")
        };
        let mut input = self.build_agent_input(&QueuedMessage {
            text: display_text.clone(),
            images: Vec::new(),
        });
        input.prompt = Some(Box::new(McpPromptRef::for_skill(skill.server, skill.uri)));

        if self.status == Status::Streaming {
            self.flash(AGENT_BUSY_MSG.into());
            vec![]
        } else {
            self.start_run(input, display_text)
        }
    }

    fn execute_custom_command(&mut self, name: &str, args: &str) -> Vec<Action> {
        let Some(cmd) = self.command_palette.find_custom_command(name) else {
            self.flash(format!("{UNKNOWN_COMMAND_PREFIX} {name}"));
            return vec![];
        };
        self.submit_or_queue(QueuedMessage {
            text: cmd.render(args),
            images: Vec::new(),
        })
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
                if let Ok(canonical) = env::current_dir() {
                    let max_entries = self.input_box.history().max_entries();
                    self.input_box.set_history(InputHistory::load(
                        &self.storage,
                        &canonical,
                        max_entries,
                    ));
                    self.state
                        .session_mut()
                        .set_cwd(canonical.to_string_lossy().into_owned());
                    self.fire_session_event(HostEvent::SessionCwdChanged {
                        cwd: &canonical.to_string_lossy(),
                    });
                }
                self.status_bar.refresh_cwd();
                self.flash(format!("cd {}", path.display()))
            }
            Err(e) => self.flash(format!("cd: {e}")),
        }
        vec![]
    }

    fn open_permissions(&mut self) -> Vec<Action> {
        let (entries, error) = self.permission_entries();
        let project_read_only = !self.permissions.project_config().is_trusted();
        self.permissions_picker.open(
            entries,
            error,
            self.background_everywhere(),
            self.runs_turn(),
            project_read_only,
        );
        vec![]
    }

    pub(super) fn handle_permissions_action(
        &mut self,
        action: PermissionsPickerAction,
    ) -> Vec<Action> {
        match action {
            PermissionsPickerAction::Delete(entry) => self.delete_permission_rule(entry),
            PermissionsPickerAction::Consumed | PermissionsPickerAction::Close => vec![],
        }
    }

    fn delete_permission_rule(&mut self, entry: PermissionEntry) -> Vec<Action> {
        match entry.layer {
            RuleLayer::Session => {
                if self.permissions.remove_session_rule(&entry.rule) {
                    self.checkpoint_now();
                    self.refresh_permissions_picker();
                } else {
                    self.flash(PERMISSION_RULE_GONE_MSG.into());
                }
                vec![]
            }
            RuleLayer::Global => {
                self.remove_saved_permission(&entry.rule, PermissionTarget::Global)
            }
            RuleLayer::Project => {
                let target = PermissionTarget::Project(self.permissions.project_config().clone());
                self.remove_saved_permission(&entry.rule, target)
            }
        }
    }

    fn remove_saved_permission(
        &mut self,
        rule: &PermissionRule,
        target: PermissionTarget,
    ) -> Vec<Action> {
        match maki_config::remove_permission_rule(
            &rule.tool,
            rule.scope.as_deref(),
            rule.effect,
            &target,
        ) {
            Ok(true) => {
                // An "always" answer saved the rule here *and* for this
                // session, and the reload hands the session over with its
                // rules, so the copy has to go with the file entry.
                self.permissions.remove_session_rule(rule);
                self.saved_rule_removals.push(rule.clone());
                self.quit_with(ExitRequest::Reload)
            }
            Ok(false) => {
                self.flash(PERMISSION_RULE_GONE_MSG.into());
                vec![]
            }
            Err(e) => {
                self.flash(e);
                vec![]
            }
        }
    }

    fn permission_entries(&self) -> (Vec<PermissionEntry>, Option<String>) {
        let mut entries: Vec<PermissionEntry> = self
            .permissions
            .session_rules_snapshot()
            .into_iter()
            .map(|rule| PermissionEntry::new(rule, RuleLayer::Session))
            .collect();
        let error = match maki_config::config_rule_views(self.permissions.project_config()) {
            Ok(views) => {
                entries.extend(views.into_iter().map(|view| {
                    let layer = match view.origin {
                        RuleOrigin::Global => RuleLayer::Global,
                        RuleOrigin::Project => RuleLayer::Project,
                    };
                    PermissionEntry::new(view.rule, layer)
                }));
                None
            }
            Err(e) => Some(e),
        };
        (entries, error)
    }

    fn refresh_permissions_picker(&mut self) {
        let (entries, _) = self.permission_entries();
        self.permissions_picker.replace(entries);
    }

    /// `/context` shows the window this chat is using. `/context 50000` caps
    /// this session, and `/context default` (also `auto`, `off`, or `0`) lifts
    /// that cap. `/context model 256000` writes the row for the focused
    /// provider and model, and `/context model default` removes it.
    fn cmd_context(&mut self, args: &str) -> Vec<Action> {
        let mut parts = args.split_whitespace();
        let Some(first) = parts.next() else {
            self.flash(self.context_status());
            return vec![];
        };
        let second = parts.next();
        if parts.next().is_some() {
            self.flash(CONTEXT_USAGE.to_string());
            return vec![];
        }
        if first == "model" {
            return self.cmd_context_model(second);
        }
        if second.is_some() {
            self.flash(CONTEXT_USAGE.to_string());
            return vec![];
        }
        let Some(cap) = context_count(first) else {
            self.flash(format!("context: {CONTEXT_USAGE}, got {first:?}"));
            return vec![];
        };
        let catalog = self.state.catalog_context_window();
        self.state.set_context_window(cap);
        self.flash(match cap {
            Some(n) if n < catalog => format!("context window: {n} tokens for this session"),
            Some(n) => format!(
                "context window: capped at {n}, the model's own {catalog} is no larger, so it applies"
            ),
            None => format!("context window restored to {catalog}"),
        });
        vec![Action::ReapplyModel]
    }

    fn cmd_context_model(&mut self, arg: Option<&str>) -> Vec<Action> {
        let Some(arg) = arg else {
            self.flash(CONTEXT_USAGE.to_string());
            return vec![];
        };
        let Some(window) = context_count(arg) else {
            self.flash(format!("context: {CONTEXT_USAGE}, got {arg:?}"));
            return vec![];
        };
        let spec = self.state.model.spec();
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
        match self.state.context_window {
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
