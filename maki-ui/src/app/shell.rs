//! The `!` and `!!` lines of the user. The host of the session runs them in its folder, and
//! tells every client what they print.

use std::collections::HashSet;
use std::sync::Arc;

use maki_agent::user_shell::told_as;
use maki_agent::{ToolDoneEvent, ToolInput, ToolOutput, ToolStartEvent};
use maki_protocol::{CommittedMessage, MessageId, ShellId, ShellRun, ShellUpdate, ToolStatus};
use maki_providers::Message;

use super::{App, MAIN_CHAT};
use crate::chat::{Chat, cap_error_text};
use crate::components::{DisplayMessage, DisplayRole, ToolStatus as RowStatus};

/// The name and the language of the row of a command.
pub(crate) const SHELL_TOOL: &str = "bash";
const SHOWN: &str = "! ";
const HIDDEN: &str = "!! ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellPrefix {
    pub prefix_len: usize,
    pub command: String,
    pub visible: bool,
}

pub(crate) fn parse_shell_prefix(text: &str) -> Option<ShellPrefix> {
    let (sigil_len, visible) = if text.starts_with("!!") {
        (2, false)
    } else if text.starts_with('!') {
        (1, true)
    } else {
        return None;
    };
    let rest = &text[sigil_len..];
    let prefix_len = if rest.starts_with(' ') {
        sigil_len + 1
    } else {
        sigil_len
    };
    let command = rest.trim();
    if command.is_empty() {
        return None;
    }
    Some(ShellPrefix {
        prefix_len,
        command: command.to_owned(),
        visible,
    })
}

/// The line of `command` in the chat, which is also how the host names the message that tells
/// the model of it.
pub(super) fn typed_as(command: &str, visible: bool) -> String {
    let sigil = if visible { SHOWN } else { HIDDEN };
    format!("{sigil}{command}")
}

/// The command of a line made by [`typed_as`].
pub(crate) fn command_of(line: &str) -> Option<&str> {
    line.strip_prefix(HIDDEN)
        .or_else(|| line.strip_prefix(SHOWN))
}

pub(crate) fn shell_code(command: String) -> ToolInput {
    ToolInput::Code {
        language: SHELL_TOOL.into(),
        code: command,
    }
}

/// A line the chat shows already, and the host has yet to say that it runs.
pub(crate) struct SentLine {
    id: ShellId,
    line: String,
}

/// The transcript with each command where it ran. The message that tells the model of one came
/// later, and would show it twice. A command whose place was cut goes last.
pub(super) fn with_shells(transcript: Vec<CommittedMessage>, shells: &[ShellRun]) -> Vec<Message> {
    let rows = |is_here: &dyn Fn(Option<&MessageId>) -> bool| -> Vec<Message> {
        let here = shells.iter().filter(|shell| is_here(shell.after.as_ref()));
        here.map(row_of).collect()
    };
    let last =
        rows(&|after| after.is_some_and(|after| transcript.iter().all(|told| told.id != *after)));
    let mut messages = rows(&|after| after.is_none());
    for CommittedMessage { id, message } in transcript {
        if !shells.iter().any(|shell| shell.id.0 == id.0) {
            messages.push(message);
        }
        messages.extend(rows(&|after| after == Some(&id)));
    }
    messages.extend(last);
    messages
}

/// What opens the rows of `shell`. [`show`] puts in how it went.
fn row_of(shell: &ShellRun) -> Message {
    let told = told_as(&shell.command, "", false);
    let line = typed_as(&shell.command, !shell.hide_from_model);
    Message {
        message_id: Some(shell.id.0.clone()),
        ..Message::user_display(told, line)
    }
}

/// Puts what `shell` printed, and how it ended, on its row.
fn show(chat: &mut Chat, shell: &ShellRun) {
    let id = shell.id.0.as_str();
    let Some(end) = &shell.ended else {
        if !shell.output.is_empty() {
            chat.shell_tool_output(id, &shell.output);
        }
        return;
    };
    let message = end.message.as_deref();
    // The body of a row can be folded, so the end goes there only if nothing else does.
    let (output, annotation) = match shell.output.as_str() {
        "" => (message.unwrap_or_default(), None),
        output => (output, message),
    };
    chat.shell_tool_done(ToolDoneEvent {
        call: None,
        id: id.to_owned(),
        tool: SHELL_TOOL.into(),
        output: Arc::new(ToolOutput::Plain(output.into())),
        is_error: end.status != ToolStatus::Done,
        annotation: annotation.map(str::to_owned),
        written_path: None,
        backgrounded: false,
    });
}

/// [`show`] for a row that was drawn anew.
pub(super) fn show_again(chat: &mut Chat, shell: &ShellRun) {
    if shell.ended.is_none() {
        chat.settle_tool(&shell.id.0, RowStatus::InProgress);
    }
    show(chat, shell);
}

impl App {
    /// Shows `line` at once. The host may be far away.
    pub(super) fn send_line(&mut self, id: ShellId, line: String) {
        self.main_chat().show_user_message(line.clone(), Vec::new());
        self.sent_lines.push(SentLine { id, line });
    }

    fn take_sent_line(&mut self, id: &ShellId) -> bool {
        let before = self.sent_lines.len();
        self.sent_lines.retain(|sent| sent.id != *id);
        self.sent_lines.len() < before
    }

    /// An update the fold has by now. Another client may have sent the line.
    pub(super) fn follow_shell(&mut self, id: &ShellId, update: &ShellUpdate) {
        let ShellUpdate::Started {
            command,
            hide_from_model,
            ..
        } = update
        else {
            let mut newest_first = self.view.shells.iter().rev();
            if let Some(shell) = newest_first.find(|shell| shell.id == *id) {
                show(&mut self.chats[MAIN_CHAT], shell);
            }
            return;
        };
        if !self.take_sent_line(id) {
            let line = typed_as(command, !hide_from_model);
            self.main_chat().show_user_message(line, Vec::new());
        }
        self.main_chat().shell_tool_start(ToolStartEvent {
            id: id.0.clone(),
            tool: SHELL_TOOL.into(),
            summary: command.clone(),
            compact_header: None,
            annotation: None,
            input: Some(shell_code(command.clone())),
            raw_input: None,
            render_header: None,
        });
    }

    /// The lines the fold does not have yet, at the end of a chat drawn from it.
    pub(super) fn show_sent_lines(&mut self) {
        let shells = &self.view.shells;
        self.sent_lines
            .retain(|sent| shells.iter().all(|shell| shell.id != sent.id));
        for sent in &self.sent_lines {
            self.chats[MAIN_CHAT].show_user_message(sent.line.clone(), Vec::new());
        }
    }

    /// Says `note` below what is on screen, unless the command ran after all.
    pub(crate) fn shell_refused(&mut self, id: &ShellId, note: &str) {
        if !self.take_sent_line(id) {
            return;
        }
        let chat = self.main_chat();
        chat.flush();
        chat.push(DisplayMessage::new(
            DisplayRole::Error,
            cap_error_text(note),
        ));
    }

    fn running_shells(&self) -> impl Iterator<Item = &ShellId> {
        let shells = self.view.shells.iter();
        shells
            .filter(|shell| shell.ended.is_none())
            .map(|shell| &shell.id)
    }

    /// The rows the end of a run leaves alone.
    pub(super) fn running_shell_rows(&self) -> HashSet<String> {
        self.running_shells().map(|id| id.0.clone()).collect()
    }

    /// Nothing runs, and the model has nothing to hear.
    pub(super) fn has_idle_shells(&self) -> bool {
        let mut shells = self.view.shells.iter();
        self.sent_lines.is_empty()
            && shells.all(|shell| shell.ended.is_some() && shell.hide_from_model)
    }

    /// The host stops none of them with a run, so each is named.
    pub(super) fn stop_shells(&self) {
        let sent = self.sent_lines.iter().map(|sent| &sent.id);
        for id in self.running_shells().chain(sent) {
            self.queue.stop_shell(id.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    const COMMAND: &str = "make";

    fn message(id: &str) -> CommittedMessage {
        CommittedMessage {
            id: MessageId(id.into()),
            message: Message {
                message_id: Some(id.into()),
                ..Message::user(id.into())
            },
        }
    }

    fn ran(id: &str, after: Option<&str>) -> ShellRun {
        ShellRun {
            id: ShellId(id.into()),
            command: COMMAND.into(),
            hide_from_model: false,
            after: after.map(|after| MessageId(after.into())),
            output: String::new(),
            ended: None,
        }
    }

    /// `sh-2` has a message, which came with the prompt behind it, and one ran right after that.
    #[test]
    fn each_command_is_once_in_the_transcript_where_it_ran() {
        let transcript = ["m-1", "sh-2", "m-2"].map(message).to_vec();
        let shells = [
            ran("sh-1", None),
            ran("sh-2", Some("m-1")),
            ran("sh-3", Some("m-1")),
            ran("sh-4", Some("sh-2")),
            ran("sh-5", Some("cut")),
        ];
        let messages = with_shells(transcript, &shells);
        let ids = messages.iter().filter_map(|it| it.message_id.as_deref());
        let expected = ["sh-1", "m-1", "sh-2", "sh-3", "sh-4", "m-2", "sh-5"];
        assert_eq!(ids.collect::<Vec<_>>(), expected);
    }

    #[test_case("ls", true ; "shown")]
    #[test_case("ls", false ; "hidden")]
    #[test_case("! ls", true ; "with_a_bang_of_its_own")]
    fn a_line_gives_its_command_back(command: &str, visible: bool) {
        assert_eq!(command_of(&typed_as(command, visible)), Some(command));
    }

    #[test_case("! ls",                     Some(ShellPrefix { prefix_len: 2, command: "ls".into(), visible: true })           ; "simple_visible")]
    #[test_case("!! ls",                    Some(ShellPrefix { prefix_len: 3, command: "ls".into(), visible: false })          ; "simple_anonymous")]
    #[test_case("! cargo test --release",   Some(ShellPrefix { prefix_len: 2, command: "cargo test --release".into(), visible: true })  ; "multi_word_command")]
    #[test_case("!! cargo build",           Some(ShellPrefix { prefix_len: 3, command: "cargo build".into(), visible: false }) ; "multi_word_anonymous")]
    #[test_case("! ",                       None                        ; "bang_space_only")]
    #[test_case("!",                        None                        ; "bang_alone")]
    #[test_case("!!",                       None                        ; "double_bang_alone")]
    #[test_case("!! ",                      None                        ; "double_bang_space_only")]
    #[test_case("hello ! world",            None                        ; "bang_mid_string")]
    #[test_case(" ! ls",                    None                        ; "leading_space")]
    #[test_case("!echo hi",                 Some(ShellPrefix { prefix_len: 1, command: "echo hi".into(), visible: true })      ; "no_space_after_bang")]
    #[test_case("!!echo hi",                Some(ShellPrefix { prefix_len: 2, command: "echo hi".into(), visible: false })     ; "no_space_after_double_bang")]
    #[test_case("!  ls",                    Some(ShellPrefix { prefix_len: 2, command: "ls".into(), visible: true })           ; "extra_spaces_trimmed")]
    fn parse_shell_prefix_cases(input: &str, expected: Option<ShellPrefix>) {
        assert_eq!(parse_shell_prefix(input), expected);
    }
}
