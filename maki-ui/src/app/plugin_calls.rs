//! What a plugin asks of the client that made it act: to go to a session, to show a task, to
//! have a file edited. All else the host answers itself.

use std::fs;
use std::mem;
use std::path::{Path, PathBuf};

use maki_protocol::{UiAnswer, UiAsk, UiCallId, UiInput};
use tempfile::Builder;

use super::App;
use super::host_windows::clean;
use crate::components::Action;

const COPY_PREFIX: &str = "maki-edit-";
const NO_FILE_NAME: &str = "that is no file";
/// Which could be any file of this machine.
const NO_TEXT: &str = "the host sent no text to edit";
const NOT_SAVED: &str = "Not saved";
pub(crate) const UNSURE: &str = "The host did not say whether it saved the file";

/// A session this process still reads. What the user typed meanwhile is for it.
pub(super) struct Opening {
    call: UiCallId,
    /// The host has answered what led here, so nothing else lets the typed keys go.
    is_acked: bool,
}

impl Opening {
    pub(super) fn acked(self) -> Self {
        Self {
            is_acked: true,
            ..self
        }
    }
}

/// A file of another host while the user edits it. It stays until its host has the text, as
/// that is nowhere else.
pub(crate) struct EditedCopy {
    dir: PathBuf,
    path: PathBuf,
    sent: String,
}

impl EditedCopy {
    /// Keeps the name of `file`, as an editor goes by it.
    pub(crate) fn of(file: &Path, text: String) -> Result<Self, String> {
        let name = file.file_name().ok_or(NO_FILE_NAME)?;
        let name = clean(&name.to_string_lossy());
        let dir = Builder::new().prefix(COPY_PREFIX).tempdir();
        let dir = dir.map_err(|error| error.to_string())?.keep();
        let path = dir.join(name);
        let copy = Self {
            dir,
            path,
            sent: text,
        };
        match fs::write(&copy.path, &copy.sent) {
            Ok(()) => Ok(copy),
            Err(error) => {
                copy.discard();
                Err(error.to_string())
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn discard(self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl App {
    /// Does it once, also if a new fold tells of it again.
    pub(super) fn begin_call(&mut self, call: &UiCallId, ask: &UiAsk) {
        if self.host_windows.begun.contains(call) {
            return;
        }
        self.host_windows.begun.push(call.clone());
        let call = call.clone();
        let action = match ask {
            UiAsk::ShowTask { task } => {
                let answer = match self.focus_task(task) {
                    Ok(()) => UiAnswer::Done,
                    Err(why) => UiAnswer::Refused { why },
                };
                return self.answer_call(call, answer);
            }
            UiAsk::OpenSession { session, focus } => Action::OpenSession {
                call,
                session: session.clone(),
                focus: *focus,
            },
            UiAsk::Edit { text: None, .. } if self.host_windows.host.is_some() => {
                let why = NO_TEXT.to_owned();
                return self.answer_call(call, UiAnswer::Refused { why });
            }
            UiAsk::Edit { path, text } => Action::EditForPlugin {
                call,
                path: path.clone(),
                text: text.clone(),
            },
        };
        self.pending_actions.push(action);
    }

    /// The host waits for `call` no more. `failed` is why it did not write the file.
    pub(super) fn call_over(&mut self, call: &UiCallId, failed: Option<&str>) {
        self.host_windows.begun.retain(|begun| begun != call);
        let copies = &mut self.host_windows.copies;
        let Some(at) = copies.iter().position(|(of, _)| of == call) else {
            return;
        };
        let (_, copy) = copies.remove(at);
        match failed {
            Some(why) => self.show_copy(&format!("{NOT_SAVED}: {}", clean(why)), &copy),
            None => copy.discard(),
        }
    }

    pub(super) fn remake_calls(&mut self) {
        let asked = &self.view.ui_calls;
        let is_asked = |begun: &UiCallId| asked.iter().any(|asked| asked.call == *begun);
        self.host_windows.begun.retain(is_asked);
        let copies = mem::take(&mut self.host_windows.copies).into_iter();
        let (waiting, lost) = copies.partition(|(call, _)| is_asked(call));
        self.host_windows.copies = waiting;
        self.show_copies(lost);
        let asked = &self.view.ui_calls;
        let asked = asked
            .iter()
            .filter(|asked| self.queue.is_for_tab(Some(&asked.to)));
        let asked: Vec<_> = asked.cloned().collect();
        for asked in asked {
            self.begin_call(&asked.call, &asked.ask);
        }
    }

    pub(crate) fn answer_call(&self, call: UiCallId, answer: UiAnswer) {
        self.queue.tell_ui(UiInput::Reply { call, answer });
    }

    /// The editor is closed.
    pub(crate) fn edited_copy(&mut self, call: UiCallId, code: i32, copy: EditedCopy) {
        let text = match fs::read_to_string(&copy.path) {
            Ok(text) => Some(text).filter(|text| *text != copy.sent),
            Err(error) => {
                let why = error.to_string();
                self.show_copy(&format!("{NOT_SAVED}: {why}"), &copy);
                return self.answer_call(call, UiAnswer::Refused { why });
            }
        };
        let has_changed = text.is_some();
        self.answer_call(call.clone(), UiAnswer::Edited { code, text });
        match has_changed {
            true => self.host_windows.copies.push((call, copy)),
            false => copy.discard(),
        }
    }

    /// The host is gone for good, or has their calls no more.
    fn show_copies(&mut self, copies: Vec<(UiCallId, EditedCopy)>) {
        for (_, copy) in copies {
            self.show_copy(UNSURE, &copy);
        }
    }

    pub(super) fn lose_copies(&mut self) {
        let copies = mem::take(&mut self.host_windows.copies);
        self.show_copies(copies);
    }

    /// In the chat, as the user has to find it.
    fn show_copy(&mut self, note: &str, copy: &EditedCopy) {
        self.show_lost(&format!("{note}. Your text is in {}", copy.path.display()));
    }

    /// What is typed from now on is for the session that `call` wants.
    pub(crate) fn awaits_opening(&mut self, call: UiCallId) {
        self.host_windows.opening = Some(Opening {
            call,
            is_acked: false,
        });
    }

    /// The session of `call` is on screen, or never will be.
    pub(crate) fn opening_is_over(&mut self, call: &UiCallId) {
        let opening = &mut self.host_windows.opening;
        let over = opening.take_if(|opening| opening.call == *call);
        if over.is_some_and(|opening| opening.is_acked) {
            let actions = self.release_typeahead();
            self.pending_actions.extend(actions);
        }
    }
}
