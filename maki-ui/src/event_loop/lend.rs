//! What gets the terminal for a while: the editor, a shell of the host, and whatever a suspend
//! lets the user do.

use std::path::Path;

use maki_protocol::{SubscriptionId, TerminalProgram, UiAnswer, UiCallId};

use super::EventLoop;
use crate::app::ByUser;
use crate::app::plugin_calls::EditedCopy;
use crate::backend::Tui;
use crate::{remote_terminal, terminal};

const SIGNED_IN: &str = "Signed in. /model lists the models";
const TERMINAL_OVER: &str = "The terminal is over";

impl EventLoop<'_> {
    /// Nothing else happens here until `act` is done with the terminal.
    pub(super) fn lend_terminal<T>(&mut self, act: impl FnOnce(&mut Tui) -> T) -> T {
        self.read_hosts(false);
        let done = {
            let _pause = self.input.pause();
            act(self.terminal)
        };
        self.focus.on_resume();
        self.read_hosts(true);
        done
    }

    fn read_hosts(&self, on: bool) {
        for rt in &self.sessions {
            rt.end.queue.reads(on);
        }
    }

    /// The session goes on meanwhile, and its news are on the screen that comes back.
    pub(super) async fn show_terminal(
        &mut self,
        client: &SubscriptionId,
        program: TerminalProgram,
        by_user: ByUser,
    ) {
        self.clear_program_status();
        self.read_hosts(false);
        let is_login = program == TerminalProgram::Login;
        let ended = {
            let _pause = self.input.pause();
            let host = &*self.ctx.api;
            let stop = async || self.stop.cancelled().await;
            remote_terminal::show(self.terminal, host, client, program, by_user, stop).await
        };
        self.read_hosts(true);
        self.focused_app().back_from_terminal();
        self.focus.on_resume();
        if let Some(reporter) = &mut self.program_resume {
            reporter.repeat();
        }
        match ended {
            Ok(0) if is_login => self.focused_app().flash(SIGNED_IN.into()),
            Ok(_) => {}
            Err(why) => self.focused_app().flash(format!("{TERMINAL_OVER}: {why}")),
        }
    }

    /// Exits with the editor's status code; `-1` (flashed on the session's
    /// app) when the editor could not be launched.
    fn open_editor(&mut self, idx: usize, path: &Path) -> i32 {
        let stop = self.stop.clone();
        let is_stopped = || stop.is_cancelled();
        match self.lend_terminal(|tui| terminal::open_in_editor(path, tui, is_stopped)) {
            Ok(code) => code,
            Err(e) => {
                self.sessions[idx].app.flash(e);
                -1
            }
        }
    }

    pub(super) fn edit_for_plugin(
        &mut self,
        idx: usize,
        call: UiCallId,
        path: &Path,
        text: Option<String>,
    ) {
        let Some(text) = text else {
            let code = self.open_editor(idx, path);
            let answer = UiAnswer::Edited { code, text: None };
            return self.sessions[idx].app.answer_call(call, answer);
        };
        match EditedCopy::of(path, text) {
            Ok(copy) => {
                let code = self.open_editor(idx, copy.path());
                self.sessions[idx].app.edited_copy(call, code, copy);
            }
            Err(why) => {
                let answer = UiAnswer::Refused { why };
                self.sessions[idx].app.answer_call(call, answer);
            }
        }
    }
}
