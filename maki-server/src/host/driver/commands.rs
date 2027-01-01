//! What clients and plugins have the session do, each command from its key to its ack.

use std::sync::Arc;

use maki_agent::agent::retitle_live;
use maki_agent::{
    AgentInput, AgentMode, Cutter, Delivery, EndReason, SessionDefaults, chat_options,
};
use maki_protocol::{
    ApiError, AskResolver, BtwId, CancelTarget, Command, CommandAck, CommandInfo, CommandKey,
    DropReason, PromptInput, QueuedWork, RejectCode, SessionEvent, SessionId, SessionView, ShellId,
    SubscriptionId, ToolCallId, feature,
};
use maki_providers::ImageSource;
use maki_providers::model::Model;
use maki_storage::sessions::{StoredWriters, normalize_title};
use unicode_segmentation::UnicodeSegmentation;

use super::Driver;
use super::clients::source;
use crate::host::acks::Reply;
use crate::host::btws::About;
use crate::host::paths::Found;
use crate::host::place::Place;
use crate::host::rules::Work;
use crate::host::ui::Windows;
use crate::host::{ended, looked_up, not_subscribed, rejected, rows, session_ref, unsupported};
use crate::projection::{Projected, changed_inboxes};
use crate::services::commands::SessionCommands;
use crate::services::quota::Asked;

const CALL_NOT_RUNNING: &str = "no call of the session runs under this id";
const SUBAGENT_NOT_RUNNING: &str = "no subagent of the session runs under this id";
const TASK_RUNNING: &str = "the task still runs";
const TASK_NOT_RUNNING: &str = "no task of the session runs under this id";
/// A title is drawn on one row, wherever it goes.
const MAX_TITLE_BYTES: usize = 256;
const BLANK_TITLE: &str = "a title needs something to show";

/// What a command names, resolved by the host before the command got here.
pub(in crate::host) struct Resolved {
    /// Of a `ConfigChange::Model`.
    pub(in crate::host) model: Option<Model>,
    /// The driver goes by this one and never by the client's spelling.
    pub(in crate::host) path: Option<Found>,
}

impl Driver {
    /// A command waits for its ack where the driver cannot give it at once.
    pub(in crate::host) fn on_command(
        &mut self,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
        found: Resolved,
        reply: Reply,
    ) {
        let sent_as = key.clone();
        let acked = match self.log.client(&by).is_some() || by.is_plugins() {
            true => self.command(by, key, command, found).transpose(),
            false => Some(Err(not_subscribed(&by))),
        };
        if let Some(acked) = acked {
            let _ = reply.send(acked);
        } else if let Some(reply) = self.acks.wait(&sent_as, reply) {
            self.draft_acks.wait(&sent_as, reply);
        }
    }

    /// A resend gets its first ack, whatever the disk says of its path by now.
    /// `None` leaves the ack to `Acks::done`.
    fn command(
        &mut self,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
        found: Resolved,
    ) -> Result<Option<CommandAck>, ApiError> {
        // A hold ends with its subscription, so one sent again under a new one
        // has to hold again.
        if matches!(command, Command::HoldWakes { .. }) {
            return self.act(&by, &key, command, found).map(Some);
        }
        for acks in [&self.acks, &self.draft_acks] {
            if let Some(resent) = acks.resend(&key) {
                return Ok(Some(resent));
            }
            if acks.is_pending(&key) {
                return Ok(None);
            }
        }
        let is_frequent = matches!(
            command,
            Command::SetDraft { .. } | Command::DrawCall { .. } | Command::Ui(_)
        );
        let ack = self.take(by, &key, command, found)?;
        let acks = match is_frequent {
            true => &mut self.draft_acks,
            false => &mut self.acks,
        };
        match &ack {
            Some(ack) => acks.keep(key, ack.clone()),
            None => acks.begin(key),
        }
        Ok(ack)
    }

    /// `None` when the moves, the rules, the plan or the windows say later how it went.
    fn take(
        &mut self,
        by: SubscriptionId,
        key: &CommandKey,
        command: Command,
        found: Resolved,
    ) -> Result<Option<CommandAck>, ApiError> {
        if let Some(work) = Work::of(&command) {
            self.rules.start(work, key.clone(), by);
            return Ok(None);
        }
        if let Command::Background { call } = &command
            && let Some(lua) = &self.lua
        {
            let chat = session_ref(&self.session)?.id();
            let ask = |call: &ToolCallId| lua.move_call(chat, call);
            let view = &self.log.view;
            self.moves.start(view, key.clone(), by, call.clone(), ask)?;
            return Ok(None);
        }
        if let Command::Plan { act } = &command
            && self.reads_plan_for(act, key, &by)
        {
            return Ok(None);
        }
        let command = match (command, &mut self.ui) {
            (Command::Ui(input), Some(ui)) => {
                return ui.command(&by, key, input, &mut self.log, &mut self.draft_acks);
            }
            (command, _) => command,
        };
        self.act(&by, key, command, found).map(Some)
    }

    fn act(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        command: Command,
        Resolved { model, path }: Resolved,
    ) -> Result<CommandAck, ApiError> {
        match command {
            Command::Prompt { input } => {
                let work = self.prompt_work(input)?;
                self.enqueue(by, key, work)
            }
            Command::Compact { instructions } => {
                let work = QueuedWork::Compact { instructions };
                self.enqueue(by, key, work)
            }
            Command::QueueRemove { item } => {
                match self.inboxes.take_back(&item.0) {
                    true => self.tell_inboxes(),
                    false => self.unqueue(item, DropReason::Removed, by)?,
                }
                Ok(CommandAck::Accepted)
            }
            Command::EndInput => {
                self.input_ended = true;
                self.end_if_drained();
                Ok(CommandAck::Accepted)
            }
            Command::Cancel { target } => self.cancel(target, by),
            Command::Answer { ask, answer } => {
                let origin = self.router.answer(&ask, answer)?;
                let resolved = SessionEvent::AskResolved {
                    id: ask,
                    resolver: AskResolver::Answered,
                };
                self.log.publish(origin, Some(by.clone()), resolved);
                self.dispatch();
                Ok(CommandAck::Accepted)
            }
            Command::Config { change } => self.configure(change, model, path, by),
            Command::SetDraft { text, writers } => self.set_draft(text, writers, by),
            Command::SetTitle { title } => self.set_title(&title, by),
            Command::SetCwd { .. } => self.set_cwd(path, by),
            Command::Plan { act } => self.act_on_plan(&act, by),
            Command::Rewind { to } => self.rewind(&to, by),
            Command::DrawCall { call, child, click } => {
                let asked = rows::Asked { call, child, click };
                let session = session_ref(&self.session)?;
                self.rows
                    .ask(asked, session, &self.log.view, &self.recorder);
                Ok(CommandAck::Accepted)
            }
            Command::Background { .. } => Err(unsupported(feature::BACKGROUND)),
            Command::TaskStop { call } => self.stop_task(&call),
            Command::TaskForget { call, part } => self.forget_task(call, part, by),
            Command::HoldWakes { on } => {
                self.log.hold_wakes(by, on);
                Ok(CommandAck::Accepted)
            }
            Command::SubagentSend { child, input } => self.send_to_subagent(key, &child, input, by),
            Command::Btw { id, question } => self.ask_btw(id, question, by),
            Command::Shell {
                command,
                hide_from_model,
            } => self.run_shell(key, command, hide_from_model, by),
            Command::ReadQuota => self.read_quota(by),
            Command::ReadModels => {
                self.lists.look_for_models();
                Ok(CommandAck::Accepted)
            }
            Command::ReadPermissionRules => Err(unsupported(feature::READ_PERMISSION_RULES)),
            Command::RemovePermissionRule { rule } => {
                self.rules.remove_own(&rule, by, &mut self.log)
            }
            Command::McpToggle { server, enabled } => self.lists.toggle(server, enabled),
            Command::Ui(_) => Err(unsupported(feature::UI)),
        }
    }

    /// `All` stops the work in flight and drops every queued item. With no run open it
    /// stops the one a result is about to start as well, which has no name yet. No run
    /// holds a side question or a command of the user, so those go on.
    fn cancel(
        &mut self,
        target: CancelTarget,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        match target {
            CancelTarget::Run { run } => {
                if self.open_root_run().is_some_and(|record| record.run == run) {
                    self.cut_run();
                }
            }
            CancelTarget::Item { item } => {
                if !self.cut_if_taken(&item, DropReason::Cancelled)
                    && self
                        .unqueue(item.clone(), DropReason::Cancelled, by)
                        .is_err()
                    && self.holds(&item)
                {
                    self.cut_run();
                }
            }
            CancelTarget::All => {
                if self.root_running() || self.hand.dispatched.is_some() {
                    self.cut_run();
                }
                if !self.root_running() {
                    self.drop_due();
                }
                self.drop_queue(DropReason::Cancelled, Some(by));
                self.end_if_drained();
            }
            CancelTarget::Subagent { child } => {
                let not_running = || rejected(RejectCode::NotRunning, SUBAGENT_NOT_RUNNING);
                let call = self
                    .log
                    .view
                    .subagents
                    .get(&child)
                    .filter(|subagent| subagent.ended.is_none())
                    .map(|subagent| subagent.origin.parent_tool_call.0.clone())
                    .ok_or_else(not_running)?;
                let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
                let ended = self.end_subagent(&call);
                if !runtime.cancel_subagent(&call) && !ended {
                    return Err(not_running());
                }
            }
            CancelTarget::Tool { call } => {
                let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
                if !runtime.cancel_call(&call.0) {
                    return Err(rejected(RejectCode::NotRunning, CALL_NOT_RUNNING));
                }
            }
            CancelTarget::Btw { id } => return self.btws.cancel(id, by, &mut self.log),
            CancelTarget::Shell { id } => return self.shells.cancel(&id, by),
        }
        Ok(CommandAck::Accepted)
    }

    /// What `/tasks` does to the task of `call`. The plugins' registry has all
    /// that runs in the background, a moved call of a subagent too, also while
    /// the session only waits for that work. Any other task is a subagent of the
    /// open run.
    fn stop_task(&self, call: &ToolCallId) -> Result<CommandAck, ApiError> {
        let lua = self
            .lua
            .as_ref()
            .ok_or_else(|| unsupported(feature::TASK_STOP))?;
        let plugin = lua.stop_task(session_ref(&self.session)?.id(), call);
        if plugin.is_none() {
            if !self.end_subagent(&call.0) {
                return Err(rejected(RejectCode::NotRunning, TASK_NOT_RUNNING));
            }
            if let Some(runtime) = self.runtime() {
                runtime.cancel_subagent(&call.0);
            }
        }
        lua.task_stopped(&self.session, call, plugin.as_deref());
        Ok(CommandAck::Accepted)
    }

    /// Tells every client what `by` set.
    pub(super) fn set(
        &mut self,
        event: SessionEvent,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        self.log.publish(None, Some(by.clone()), event);
        Ok(CommandAck::Accepted)
    }

    /// Whoever says one saw all of the box, also what waited in there as the host opened the
    /// session.
    fn set_draft(
        &mut self,
        text: String,
        writers: Option<StoredWriters>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        self.recorder.let_go_of_held();
        self.set(SessionEvent::Draft { text, writers }, by)
    }

    fn set_title(&mut self, title: &str, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        let title = stored_title(title).map_err(|why| rejected(RejectCode::InvalidValue, why))?;
        self.recorder.set_title(title.clone());
        if let Ok(session) = session_ref(&self.session) {
            retitle_live(session.id(), title.clone());
        }
        self.set(SessionEvent::Title { title }, by)
    }

    /// The process stays where it is, and so does the root of the session's
    /// permissions, or a client could give the agent a folder by moving there.
    fn set_cwd(&mut self, cwd: Option<Found>, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let usage_cwd = self
            .usage_cwd
            .as_ref()
            .ok_or_else(|| unsupported(feature::SET_CWD))?;
        self.takes_changes()?;
        let cwd = looked_up(cwd)?;
        let stored = cwd.to_string_lossy().into_owned();
        usage_cwd.store(Arc::new(stored.clone()));
        self.recorder.set_cwd(stored);
        self.cwd.clone_from(&cwd);
        self.place = Place::at(&cwd);
        let set = self.set(SessionEvent::Cwd { cwd }, by);
        self.place.tell(&mut self.log);
        set
    }

    /// A task of an earlier process is only in the recorder. One nobody knows, or
    /// that is forgotten already, is as gone as the sender wants it.
    fn forget_task(
        &mut self,
        call: ToolCallId,
        part: Option<String>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        let view = &self.log.view;
        if view.runs_task(&call, part.as_deref()) {
            return Err(rejected(RejectCode::StillRunning, TASK_RUNNING));
        }
        let is_told = view.is_forgotten(&call, part.as_deref());
        let mut is_known = has_task(view, &call, part.as_deref());
        if part.is_none() {
            is_known |= self.recorder.forget(&call.0);
            self.projection.forget(&call.0);
        }
        if is_told || !is_known {
            return Ok(CommandAck::Accepted);
        }
        if part.is_none() {
            self.recorder.mark_forgotten(&call.0);
        }
        self.set(SessionEvent::TaskForgotten { call, part }, by)
    }

    fn ask_btw(
        &mut self,
        id: BtwId,
        question: String,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let about = About {
            connection: runtime.connection(),
            session: runtime.session_ref().clone(),
            opts: chat_options(&self.defaults()),
        };
        self.btws.start(id, question, about, by, &mut self.log)
    }

    /// Runs `command` as the user who runs the host, and asks nobody. It is input
    /// like a prompt, and only a client's `Command::Shell` gets here: no text of a
    /// prompt, a plugin or the model is read as one. A key the session knows is a
    /// resend, so it runs once.
    fn run_shell(
        &mut self,
        key: &CommandKey,
        command: String,
        hide_from_model: bool,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let id = ShellId(key.0.clone());
        if self.shells.knows(&self.log.view, &id) {
            return Ok(CommandAck::Accepted);
        }
        if self.input_ended || self.runtime().is_none() {
            return Err(ended(&self.session));
        }
        let cwd = self.cwd.clone();
        self.shells
            .start(id, command, hide_from_model, cwd, by, &mut self.log)
    }

    /// The ack comes before any provider answered.
    fn read_quota(&mut self, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let slot = runtime.connection().borrow().clone();
        let stored = self.recorder.session();
        let billed = stored
            .iter()
            .flat_map(|stored| stored.usage_by_spec().keys());
        let config = self.log.view.config.as_ref();
        let asked = Asked {
            model: config.map(|config| config.model.as_str()),
            slot,
            billed: billed.map(String::as_str).collect(),
            live: self.registration.live(),
        };
        if let Some(providers) = self.quotas.read(asked, by) {
            self.log
                .publish(None, Some(by.clone()), SessionEvent::Quota { providers });
        }
        Ok(CommandAck::Accepted)
    }

    /// Hands `input` to the inbox of the running subagent `child`, read at
    /// its next turn boundary under the subagent's own settings, the way a
    /// message typed in its tab always went. A subagent that ended, or was
    /// never announced, is not running.
    fn send_to_subagent(
        &mut self,
        key: &CommandKey,
        child: &SessionId,
        input: PromptInput,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let not_running = || rejected(RejectCode::NotRunning, SUBAGENT_NOT_RUNNING);
        let (control, opts) = self
            .log
            .view
            .subagents
            .get(child)
            .filter(|subagent| subagent.ended.is_none())
            .and_then(|subagent| self.inboxes.get(&subagent.origin.parent_tool_call.0))
            .ok_or_else(not_running)?;
        let PromptInput { text, images } = input;
        let images = images.into_iter().map(ImageSource::from).collect();
        let defaults = SessionDefaults {
            workflow: false,
            ..self.defaults()
        };
        let mut message = AgentInput::from_defaults(
            text,
            AgentMode::Build,
            images,
            defaults,
            source(&self.log, Some(by)),
        );
        if let Some(opts) = opts {
            message.thinking = opts.thinking;
            message.fast = opts.fast;
        }
        control
            .send_as(key.0.clone(), message, Delivery::NextTurn)
            .map_err(|reason| rejected(RejectCode::NotRunning, &reason.to_string()))?;
        self.tell_inboxes();
        Ok(CommandAck::Accepted)
    }

    /// Asked after each step, since nothing says that a plugin put a message in.
    pub(super) fn tell_inboxes(&mut self) {
        let inbox_of = |call: &str| self.inboxes.get(call).map(|(control, _)| control);
        for Projected { origin, event } in changed_inboxes(&self.log.view, inbox_of) {
            self.log.publish(origin, None, event);
        }
    }

    /// Ends the subagent `call` opened, as stopped by the user. The runtime's
    /// own stops only cancel, which reads as a turn cut from above, and the
    /// parent would be told how to resume what the user just stopped. `false`
    /// when it had ended.
    fn end_subagent(&self, call: &str) -> bool {
        self.inboxes
            .get(call)
            .is_some_and(|(control, _)| control.end(EndReason::Stopped(Cutter::User)))
    }

    /// Each change replaces the whole list, so an unchanged one says nothing.
    pub(super) fn publish_commands(&mut self) {
        let commands = offered(&self.commands, self.ui.as_ref());
        if commands != self.log.view.commands {
            self.log
                .publish(None, None, SessionEvent::Commands { commands });
        }
    }
}

/// What a client can type.
pub(super) fn offered(commands: &SessionCommands, ui: Option<&Windows>) -> Vec<CommandInfo> {
    let hosted = commands.list();
    match ui {
        Some(ui) => ui.beside(hosted),
        None => hosted,
    }
}

/// `title` up to [`MAX_TITLE_BYTES`], cut between two characters as a reader
/// sees them, since half of a joined emoji is another one.
fn cut_to_row(title: &str) -> String {
    let ends = title.grapheme_indices(true).map(|(at, _)| at);
    let ends = ends.chain([title.len()]);
    let end = ends.take_while(|end| *end <= MAX_TITLE_BYTES).last();
    normalize_title(&title[..end.unwrap_or_default()])
}

/// A title somebody gives a session, as every session stores and shows it.
pub fn stored_title(title: &str) -> Result<String, &'static str> {
    let title = cut_to_row(&normalize_title(title));
    match title.is_empty() {
        true => Err(BLANK_TITLE),
        false => Ok(title),
    }
}

/// Whether the fold has the task, or the `part` of it.
fn has_task(view: &SessionView, call: &ToolCallId, part: Option<&str>) -> bool {
    let state = view.root.calls.get(call);
    match part {
        Some(part) => {
            state.is_some_and(|state| state.call.parts.iter().any(|listed| listed.id == part))
        }
        None => state.is_some() || view.tasks_of(call).next().is_some(),
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::{Seq, Sequenced, ToolCall, ToolPart, ToolStatus};
    use test_case::test_case;

    use super::*;

    const ITEM: &str = "k-1";
    const CALL: &str = "toolu_batch";
    const PART: &str = "1";
    const DONE_PART: &str = "2";

    /// A moved call with a part that is done and one that `ends` with it.
    fn batch(ends: bool) -> SessionView {
        let part = |id: &str, status: ToolStatus| ToolPart {
            id: id.into(),
            name: id.into(),
            tool: id.into(),
            status,
        };
        let status = match ends {
            true => ToolStatus::Done,
            false => ToolStatus::Running,
        };
        let call = ToolCall {
            id: ToolCallId(CALL.into()),
            tool: CALL.into(),
            status: ToolStatus::Done,
            summary: None,
            raw_input: None,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: !ends,
            parts: vec![part(DONE_PART, ToolStatus::Done), part(PART, status)],
            output: None,
            header: None,
            duration_ms: None,
            moved_at: Some(0),
            ended_at: None,
        };
        let mut view = SessionView::default();
        view.apply(&Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event: SessionEvent::ToolCall { call },
        });
        view
    }

    #[test_case(false, None, (true, true) ; "a_call_with_a_part_at_work")]
    #[test_case(false, Some(PART), (true, true) ; "the_part_at_work")]
    #[test_case(false, Some(DONE_PART), (false, true) ; "a_part_that_is_done_meanwhile")]
    #[test_case(false, Some(ITEM), (false, false) ; "a_part_it_never_had")]
    #[test_case(true, None, (false, true) ; "a_call_that_ended")]
    #[test_case(true, Some(PART), (false, true) ; "the_last_part_of_one_that_ended")]
    fn a_part_of_a_call_is_forgotten_by_itself(
        ends: bool,
        part: Option<&str>,
        expected: (bool, bool),
    ) {
        let (view, call) = (batch(ends), ToolCallId(CALL.into()));
        let asked = (view.runs_task(&call, part), has_task(&view, &call, part));
        assert_eq!(asked, expected);
    }
}
