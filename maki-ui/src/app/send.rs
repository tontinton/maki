//! What Enter does with the input box, and whether the plugins that wrote in it may have that
//! done.

use crossterm::event::{KeyCode, KeyEvent};
use maki_lua::{Permission, PluginReach};
use maki_protocol::{AskAnswer, AskId, ShellId};

use super::plugin_input::InputWriter;
use super::shell::{ShellPrefix, typed_as};
use super::typeahead::Sight;
use super::{App, MAIN_CHAT, shell};
use crate::agent::shared_queue::mint_key;
use crate::components::command::{CommandAction, CommandPalette, PluginAccess, SUBMITS_PROMPT};
use crate::components::input::{Submission, sent_text};
use crate::components::{Action, is_ctrl};
use crate::text_buffer::TextBuffer;

pub(super) const EXIT_WORD: &str = "exit";
pub(super) const EXIT_COMMAND: &str = "/exit";
const SHELL_CD_REFUSED_MSG: &str = "Only /cd can change the working directory";
pub(super) const INPUT_CHANGED_UNSENT: &str =
    "The input changed while you typed. Press Enter to send.";
pub(crate) const SEND_MESSAGE: &str = "sending a chat message";
pub(crate) const RUN_SHELL_LINE: &str = "running a shell line";
const RUNS_SHELL: PluginAccess = PluginAccess::Needs(&[Permission::Run]);
pub(crate) const WRITTEN_COMMAND: &str = "command";
pub(crate) const WRITTEN_SHELL_LINE: &str = "shell line";
pub(crate) const WRITTEN_EXIT: &str = "exit line";
pub(crate) const WRITTEN_MESSAGE: &str = "message";
pub(crate) const TYPE_IT_YOURSELF: &str = "retype it yourself in a fresh input";

/// A writer whose name was lost, like that of a draft read back from disk.
pub(crate) const UNKNOWN_WRITER: &str = "a plugin";

/// For a typed key `Swallowed` and `Handled` mean the same thing, the key is
/// used up. A plugin's submit has to tell them apart, because a swallowed
/// Enter ran nothing and sent nothing.
pub(super) enum PaletteKey {
    Passthrough,
    Swallowed,
    Handled,
    /// Enter would run a command a sender may not, and left it in the input.
    Refused(String),
}

/// What Enter does with the input once the command palette passed it on.
/// The send, the check a plugin's send passes first and the check on the
/// plugins that wrote the text all read it here, so they cannot disagree.
pub(super) enum Sending {
    /// Retries the turn a login cut short, whatever the input holds.
    AuthRetry,
    Nothing,
    /// `exit`, which quits like `/exit`.
    Exit,
    Shell(ShellPrefix),
    Message,
}

impl Sending {
    /// What Enter sends {text} as, once the command palette passed it on
    /// and no login retry waits.
    pub(super) fn of(text: &str, has_images: bool) -> Self {
        if text.is_empty() && !has_images {
            return Self::Nothing;
        }
        if text.trim() == EXIT_WORD {
            return Self::Exit;
        }
        if let Some(prefix) = shell::parse_shell_prefix(text) {
            return Self::Shell(prefix);
        }
        Self::Message
    }

    /// A plugin needs what the direct way needs: `exit` what `/exit` needs,
    /// a shell line `run` since it starts a process, and a message what a
    /// turn needs, even one that waits in the queue first.
    pub(super) fn refusal(&self, caller: &PluginReach, palette: &CommandPalette) -> Option<String> {
        match self {
            Self::Nothing => None,
            Self::Exit => palette.resolve_for_plugin(EXIT_COMMAND, caller).err(),
            Self::Shell(_) => RUNS_SHELL.refusal(RUN_SHELL_LINE, caller),
            Self::AuthRetry | Self::Message => SUBMITS_PROMPT.refusal(SEND_MESSAGE, caller),
        }
    }

    /// What the text is called when each plugin that wrote it has to pass
    /// [`Self::refusal`] too, `None` when nothing of it goes out. A message
    /// is held to it as well, because the user cannot be trusted to have
    /// read it. A plugin can hide text in more ways than we could ever spot,
    /// like a conceal, a char that draws nothing or a line scrolled away.
    /// A login retry sends none of the text.
    fn written_as(&self) -> Option<&'static str> {
        match self {
            Self::Exit => Some(WRITTEN_EXIT),
            Self::Shell(_) => Some(WRITTEN_SHELL_LINE),
            Self::Message => Some(WRITTEN_MESSAGE),
            Self::AuthRetry | Self::Nothing => None,
        }
    }

    /// Whether Enter acts on the text right away rather than handing it to
    /// the model.
    pub(super) fn runs(&self) -> bool {
        matches!(self, Self::Exit | Self::Shell(_))
    }
}

/// Why a send may not go out. A key typed blind to what it would send sends
/// nothing, see [`Sight`]. Otherwise {refusal} is asked of {caller}, the
/// plugin sending if any.
fn send_refusal(
    sight: Sight,
    caller: Option<&PluginReach>,
    refusal: impl FnOnce(&PluginReach) -> Option<String>,
) -> Option<String> {
    if sight.blind {
        return Some(INPUT_CHANGED_UNSENT.to_owned());
    }
    caller.and_then(refusal)
}

/// Why Enter may not send {what} the plugins that wrote {buffer} left
/// there: {refusal}, asked of each of them. A plugin with `input` may write
/// anything, so what one of them could not run itself waits for the user to
/// retype it in a fresh input.
fn written_refusal(
    buffer: &TextBuffer,
    what: &str,
    refusal: impl Fn(&PluginReach) -> Option<String>,
) -> Option<String> {
    let refused: Vec<(&PluginReach, String)> = buffer
        .writers()
        .iter()
        .filter_map(|writer| Some((writer, refusal(writer)?)))
        .collect();
    let (_, reason) = refused.first()?;
    let names = refused
        .iter()
        .map(|(writer, _)| writer.owner().map_or(UNKNOWN_WRITER, AsRef::as_ref))
        .collect::<Vec<_>>()
        .join(", ");
    tracing::info!(
        what,
        writers = %names,
        reason = %reason,
        "send refused: a plugin wrote what it may not run"
    );
    Some(format!(
        "{names} wrote part of this {what}: {TYPE_IT_YOURSELF} ({reason})"
    ))
}

impl App {
    /// Ctrl keys pass the palette by, as they always did: `Ctrl+C` closes it
    /// and the rest belong to the input box and the built-in bindings. So does
    /// every key while the chat input is not what the keys reach: the `<Tab>` a
    /// plan form hands on must not complete a `/` command hidden behind it. So
    /// does ↑/↓ over an untouched recall, or a recalled command would trap the
    /// history walk in the palette it opens.
    ///
    /// The command an Enter would run is checked first, the way
    /// `maki.api.run_command` checks it, see [`send_refusal`], also for the
    /// plugins that wrote the text, see [`written_refusal`].
    pub(super) fn dispatch_command_palette(
        &mut self,
        key: KeyEvent,
        sight: Sight,
        caller: Option<&PluginReach>,
    ) -> PaletteKey {
        if !self.input_focused() || is_ctrl(&key) {
            return PaletteKey::Passthrough;
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Down) && self.input_box.is_untouched_recall() {
            return PaletteKey::Passthrough;
        }
        if key.code == KeyCode::Enter
            && let Some(name) = self.command_palette.enter_target(&self.input_box.buffer)
        {
            let palette = &self.command_palette;
            let refusal = |plugin: &PluginReach| palette.resolve_for_plugin(&name, plugin).err();
            if let Some(refusal) = send_refusal(sight, caller, refusal)
                .or_else(|| written_refusal(&self.input_box.buffer, WRITTEN_COMMAND, refusal))
            {
                return PaletteKey::Refused(refusal);
            }
        }
        match self.command_palette.handle_key(key, &self.input_box.buffer) {
            CommandAction::Consumed => PaletteKey::Swallowed,
            CommandAction::Execute(cmd) => {
                // Commands act on the session, so the main chat comes to
                // front. Save the line first, then clear the box, or the
                // command would stay behind as the subagent chat's draft.
                if !cmd.args.is_empty() {
                    self.input_box.remember(cmd.line());
                }
                let is_his = caller.is_none() && self.input_box.buffer.writers().is_empty();
                self.input_box.discard();
                self.set_active_chat(MAIN_CHAT);
                match is_his {
                    true => self.execute_typed(cmd),
                    false => self.execute_submitted(cmd),
                }
                PaletteKey::Handled
            }
            CommandAction::Complete(text) => {
                self.input_box.rewrite_input(&text);
                self.input_box.buffer.move_to_end();
                self.input_changed(InputWriter::Anyone);
                PaletteKey::Handled
            }
            CommandAction::Passthrough => PaletteKey::Passthrough,
        }
    }

    pub(super) fn input_sending(&self) -> Sending {
        let input = &self.input_box;
        self.sending(sent_text(input.buffer.value()), input.has_images())
    }

    fn sending(&self, text: &str, has_images: bool) -> Sending {
        if self.turn_awaits_auth() {
            return Sending::AuthRetry;
        }
        Sending::of(text, has_images)
    }

    /// Sends the input the way Enter does. {sending} is what
    /// [`Self::input_sending`] read it as. It goes out only when {caller} may
    /// send it, see [`send_refusal`], and so may every plugin that wrote it,
    /// see [`written_refusal`]. A login retry sends none of the text, so it
    /// leaves the input as it was.
    pub(super) fn send_input(
        &mut self,
        sending: Sending,
        sight: Sight,
        caller: Option<&PluginReach>,
    ) -> Result<(), String> {
        if matches!(sending, Sending::Message | Sending::Shell(_)) && self.is_over() {
            return Err(self.why_over().to_owned());
        }
        if !matches!(sending, Sending::Nothing) {
            let refusal = |plugin: &PluginReach| sending.refusal(plugin, &self.command_palette);
            if let Some(refusal) = send_refusal(sight, caller, refusal)
                .or_else(|| written_refusal(&self.input_box.buffer, sending.written_as()?, refusal))
            {
                return Err(refusal);
            }
        }
        let sub = if matches!(sending, Sending::AuthRetry) {
            Submission::default()
        } else {
            self.input_box.submit().unwrap_or_default()
        };
        self.submit(sub);
        Ok(())
    }

    /// For a prompt that maki starts with.
    pub(crate) fn handle_submit(&mut self, sub: Submission) -> Vec<Action> {
        self.submit(sub);
        self.take_actions()
    }

    pub(super) fn submit(&mut self, sub: Submission) {
        let sending = self.sending(&sub.text, !sub.images.is_empty());
        self.retry_auth();
        match sending {
            Sending::Exit => self.quit(),
            // The prompt maki started with. An Enter sends none of the box.
            Sending::AuthRetry if !sub.text.is_empty() => {
                self.keep_draft(&sub.text);
            }
            Sending::AuthRetry | Sending::Nothing => {}
            Sending::Shell(prefix) => self.run_shell_line(prefix),
            // The palette was closed over it.
            Sending::Message if self.command_palette.is_host_command(&sub.text) => {
                self.run_on_host(sub.text)
            }
            Sending::Message if self.is_main_chat() => self.submit_prompt(sub.into()),
            Sending::Message => self.queue_for_subagent(sub.into()),
        }
    }

    fn run_shell_line(&mut self, prefix: ShellPrefix) {
        // The shell belongs to the session, not to the subagent being watched,
        // so the main chat comes to front where the output lands.
        self.set_active_chat(MAIN_CHAT);
        let cmd = prefix.command.trim();
        if cmd == "cd" || cmd.starts_with("cd ") {
            self.flash(SHELL_CD_REFUSED_MSG.into());
        }
        let id = ShellId(mint_key().0);
        let line = typed_as(&prefix.command, prefix.visible);
        self.send_line(id.clone(), line.clone());
        let ShellPrefix {
            command, visible, ..
        } = prefix;
        self.queue.tab.run_shell(id, line, command, visible);
    }

    /// The main turn waits on expired credentials: its own run or a
    /// subagent still on it. A task off the turn waits without holding it.
    pub(super) fn turn_awaits_auth(&self) -> bool {
        self.lapsed_logins()
            .any(|(_, idx)| self.chats[idx].plugin.is_none())
    }

    /// One Enter retries every parked run: a lapsed login fails each of
    /// them, and one left out would wait forever.
    fn retry_auth(&mut self) {
        let asks: Vec<AskId> = self.lapsed_logins().map(|(ask, _)| ask.clone()).collect();
        for ask in asks {
            self.answer(ask, AskAnswer::Auth);
        }
    }

    pub(super) fn answer(&mut self, ask: AskId, answer: AskAnswer) {
        self.answered_asks.insert(ask.clone());
        self.queue.tab.answer(ask, answer);
    }
}
