//! How maki ends, by the user or by `--exit-on-done`.

use std::time::{Duration, Instant};

use maki_config::project;
use maki_config::project::{GatedFile, TrustState};

use super::App;
use crate::app::tasks::count_phrase;
use crate::components::ExitRequest;

pub(super) const QUIT_ONE_RUNNING: &str = "1 background task stops if you quit again";
pub(super) const QUIT_MANY_RUNNING_SUFFIX: &str = " background tasks stop if you quit again";
pub(super) const RELOAD_ONE_RUNNING: &str = "1 background task would stop. /reload! reloads anyway";
const RELOAD_MANY_RUNNING_SUFFIX: &str = " background tasks would stop. /reload! reloads anyway";
pub(crate) const NOTHING_TO_TRUST_MSG: &str = "nothing to trust in this folder";
pub(crate) const ALREADY_TRUSTED_MSG: &str = "this folder is already trusted";
pub(crate) const TRUSTED_VACANT_MSG: &str =
    "Trusted this folder, project answers are saved from now on";
pub(super) const TRUSTED_PREFIX: &str = "Trusted this folder: ";

/// `--exit-on-done`: the end of a turn exits the app.
pub(super) struct ExitOnDone {
    /// How long a successful exit waits for background work, `None` for not
    /// at all. One deadline, from the first held exit on, covers the whole
    /// wait, so a chain of woken runs cannot keep the process up.
    pub(super) background_wait: Option<Duration>,
}

/// What a yes for the folder is told as, which covers these `files` of the project.
pub(crate) fn trusted_words(files: &[String]) -> String {
    match files.is_empty() {
        true => TRUSTED_VACANT_MSG.to_owned(),
        false => format!("{TRUSTED_PREFIX}{}", files.join(", ")),
    }
}

impl App {
    /// With background tasks running, quitting takes a second press, the way
    /// Esc does.
    pub(super) fn quit(&mut self) {
        let running = self.background_everywhere();
        let armed = self
            .last_quit
            .take()
            .is_some_and(|t| t.elapsed() < self.status_bar.flash_duration);
        if !armed && self.warn_if_running(running, QUIT_ONE_RUNNING, QUIT_MANY_RUNNING_SUFFIX) {
            self.last_quit = Some(Instant::now());
            return;
        }
        self.quit_with(ExitRequest::Success);
    }

    /// An exit the user asks for goes now, never held by
    /// [`Self::awaits_background`].
    pub(crate) fn quit_with(&mut self, req: ExitRequest) {
        self.save_input_history();
        self.exit_request = req;
        self.exit_on_done = None;
        self.notifications.on_manual_exit();
    }

    /// A press is easy to repeat, a typed command is not, so with background
    /// tasks running a reload takes the bang.
    pub(super) fn reload(&mut self, force: bool) {
        let running = self.background_everywhere();
        if force || !self.warn_if_running(running, RELOAD_ONE_RUNNING, RELOAD_MANY_RUNNING_SUFFIX) {
            self.quit_with(ExitRequest::Reload);
        }
    }

    /// `maki trust` lives outside the TUI, so without this a "not now" or a
    /// `.maki/` created mid-session is unrecoverable without quitting.
    pub(super) fn trust_folder(&mut self, trust: &TrustState) {
        let Some(question) = trust.grantable() else {
            let reason = match trust {
                TrustState::Trusted => ALREADY_TRUSTED_MSG,
                _ => NOTHING_TO_TRUST_MSG,
            };
            return self.flash(reason.into());
        };
        if let Err(error) = project::grant(&self.storage, question) {
            return self.flash(error);
        }
        let covered: Vec<String> = question.present.iter().map(GatedFile::to_string).collect();
        self.flash(trusted_words(&covered));
        self.quit_with(ExitRequest::Reload);
    }

    /// Flashes how many background tasks are {running}, if any, and says
    /// whether it did, so the caller holds off.
    fn warn_if_running(&mut self, running: usize, one: &str, many_suffix: &str) -> bool {
        if running == 0 {
            return false;
        }
        self.flash(count_phrase(running, one, many_suffix));
        true
    }

    /// Background tasks of every open session. They all run in the one Lua
    /// host, which a quit or a reload ends.
    fn background_everywhere(&self) -> usize {
        self.background_here() + self.background_elsewhere
    }

    /// Those of this session that end with it. On another host they go on.
    pub(crate) fn background_here(&self) -> usize {
        match self.own_host {
            Some(_) => self.running_background_tasks().count(),
            None => 0,
        }
    }

    pub(crate) fn exit_when_done(&mut self, background_wait: Option<Duration>) {
        self.exit_on_done = Some(ExitOnDone { background_wait });
    }

    pub(crate) fn exits_on_done(&self) -> bool {
        self.exit_on_done.is_some()
    }

    /// `--exit-on-done` holds a successful exit while work a run moved to the
    /// background is out: its result wakes a run, and that run's drain exits.
    /// A failed turn exits with its error. Once the deadline lapses the exit
    /// goes, the work stops with the process and the meta keeps its receipts.
    /// A result that is in still gets its run, unless that waits for a user. A compaction
    /// a plugin asked for goes on to its end, which says whether a result waits behind it.
    pub(crate) fn awaits_background(&self, now: Instant) -> bool {
        let has_result = self.view.wakes && !self.awaiting_input();
        let is_in_time = self.background_deadline.is_some_and(|until| now < until);
        self.exits_on_done()
            && self.exit_request == ExitRequest::Success
            && (has_result
                || self.open_run().is_some()
                || is_in_time && !self.view.background.is_empty())
    }

    pub(crate) fn clear_exit_request(&mut self) {
        self.exit_request = ExitRequest::None;
    }
}
