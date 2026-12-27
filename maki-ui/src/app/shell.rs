use std::collections::HashSet;
use std::sync::Arc;

pub(crate) use maki_agent::user_shell::ShellEvent;
use maki_agent::user_shell::told_as;
use maki_agent::{CancelTrigger, ToolDoneEvent, ToolInput, ToolOutput, ToolStartEvent};
use maki_providers::Message;

use super::App;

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

#[derive(Default)]
pub(crate) struct ShellState {
    cancel_triggers: Vec<CancelTrigger>,
    pending_results: Vec<Message>,
    id_counter: u64,
    active_ids: HashSet<String>,
}

impl ShellState {
    pub fn reserve_id(&mut self) -> String {
        self.id_counter += 1;
        let id = format!("shell-{}", self.id_counter);
        self.active_ids.insert(id.clone());
        id
    }

    pub fn active_ids(&self) -> &HashSet<String> {
        &self.active_ids
    }

    /// False for a command whose session is gone, see [`Self::forget`].
    pub fn release_id(&mut self, id: &str) -> bool {
        self.active_ids.remove(id)
    }

    pub fn is_idle(&self) -> bool {
        self.active_ids.is_empty() && self.pending_results.is_empty()
    }

    /// The output belongs to the session it was typed in, so the next one in
    /// this tab must not send it, not even from a command still running.
    pub fn forget(&mut self) {
        self.active_ids.clear();
        self.pending_results.clear();
    }

    pub fn add_trigger(&mut self, trigger: CancelTrigger) {
        self.cancel_triggers.push(trigger);
    }

    pub fn cancel_all(&mut self) {
        for trigger in self.cancel_triggers.drain(..) {
            trigger.cancel();
        }
    }

    pub fn push_result(&mut self, msg: Message) {
        self.pending_results.push(msg);
    }

    pub fn drain_results(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.pending_results)
    }
}

impl App {
    pub(crate) fn handle_shell_event(&mut self, event: ShellEvent) {
        match event {
            ShellEvent::Start { id, command } => {
                self.main_chat().shell_tool_start(ToolStartEvent {
                    id,
                    tool: "bash".into(),
                    summary: command.clone(),
                    compact_header: None,
                    annotation: None,
                    input: Some(ToolInput::Code {
                        language: "bash".into(),
                        code: command,
                    }),
                    raw_input: None,
                    render_header: None,
                });
            }
            ShellEvent::Output { id, content } => {
                self.main_chat().shell_tool_output(&id, &content);
            }
            ShellEvent::Done {
                id,
                command,
                output,
                is_error,
                visible,
            } => {
                let result_msg =
                    visible.then(|| Message::user(told_as(&command, &output, is_error)));
                self.main_chat().shell_tool_done(ToolDoneEvent {
                    call: None,
                    id: id.clone(),
                    tool: "bash".into(),
                    output: Arc::new(ToolOutput::Plain(output.into())),
                    is_error,
                    annotation: None,
                    written_path: None,
                    backgrounded: false,
                });
                if self.shell.release_id(&id)
                    && let Some(msg) = result_msg
                {
                    self.shell.push_result(msg);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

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
