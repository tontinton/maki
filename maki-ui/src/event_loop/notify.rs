//! What the terminal is told of the sessions: notifications, the status of the program, and
//! which session it is to open again.

use std::env;
use std::time::{Duration, Instant};

use tracing::warn;

use super::{EventLoop, SessionStatus};
use crate::app::{Attention, Notification};
use crate::terminal::{BlockedKind, ProgramState};

/// Maki never turns focus reporting on under Windows, so anything that looks
/// like a focus record there is a guess rather than a report.
const TRUSTS_FOCUS_EVENTS: bool = !cfg!(windows);

/// How long input keeps an unproven terminal counting as watched. Short on
/// purpose: suppressing wrongly hides a finished turn, notifying wrongly only
/// costs a bell.
pub(super) const INPUT_IMPLIES_WATCHING: Duration = Duration::from_secs(30);

pub(super) fn select_notification(
    selected: Option<Notification>,
    candidate: Option<Notification>,
) -> Option<Notification> {
    match (selected, candidate) {
        (Some(current), Some(candidate)) if candidate.is_urgent() && !current.is_urgent() => {
            Some(candidate)
        }
        (selected @ Some(_), _) => selected,
        (None, candidate) => candidate,
    }
}

/// The OSC 7501 kinds stop at permission, question and auth, so the plan
/// menu passes as a question and the package review as a permission.
pub(super) fn blocked_kind(attention: &Attention) -> BlockedKind {
    match attention {
        Attention::Permission { .. } | Attention::PackReview => BlockedKind::Permission,
        Attention::Question | Attention::PlanReady => BlockedKind::Question,
        Attention::Authentication => BlockedKind::Auth,
    }
}

/// The terminal brings back a single session, and opening an empty tab should
/// not make it forget the one next to it. Each tab says whether it has content.
pub(super) fn select_program_resume<T>(
    mut tabs: impl Iterator<Item = (bool, T)> + Clone,
    focused: usize,
) -> Option<T> {
    let has_content = |tab: &(bool, T)| tab.0;
    let tab = tabs.clone().nth(focused).filter(has_content);
    let (_, tab) = tab.or_else(|| tabs.find(has_content))?;
    Some(tab)
}

fn program_state_rank(state: ProgramState) -> u8 {
    match state {
        ProgramState::Idle => 0,
        ProgramState::Done => 1,
        ProgramState::Error => 2,
        ProgramState::Working => 3,
        ProgramState::Blocked(_) => 4,
    }
}

pub(super) fn select_program_status<T>(
    candidates: impl Iterator<Item = (ProgramState, bool, T)>,
) -> Option<(ProgramState, T)> {
    candidates
        .max_by_key(|&(state, focused, _)| (program_state_rank(state), focused))
        .map(|(state, _, payload)| (state, payload))
}

/// Whether the user is watching this terminal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Focus {
    /// No focus report has arrived yet. Terminals that never send one (GNU
    /// screen, tmux without `focus-events on`) stay here for good, and one
    /// never arrives while the user simply keeps the window focused, so
    /// recent input is the only evidence available.
    Unproven {
        last_input: Option<Instant>,
    },
    Focused,
    Unfocused,
}

impl Default for Focus {
    fn default() -> Self {
        Self::Unproven { last_input: None }
    }
}

impl Focus {
    /// A prompt parks the agent on the user, so it rings even while they
    /// watch. A finished turn they can already see is just noise.
    pub(super) fn allows(self, notification: &Notification) -> bool {
        notification.is_urgent() || !self.is_watched()
    }

    fn is_watched(self) -> bool {
        match self {
            Self::Focused => true,
            Self::Unfocused => false,
            Self::Unproven { last_input } => {
                last_input.is_some_and(|at| at.elapsed() < INPUT_IMPLIES_WATCHING)
            }
        }
    }

    pub(super) fn report(&mut self, reported: Self) {
        if TRUSTS_FOCUS_EVENTS {
            *self = reported;
        }
    }

    /// Typing proves the user was here just now. It never latches: without a
    /// report to clear it, a terminal that cannot send `FocusLost` would go
    /// quiet for good, so the evidence expires on its own.
    pub(super) fn note_input(&mut self) {
        match self {
            Self::Unfocused => *self = Self::Focused,
            Self::Unproven { last_input } => *last_input = Some(Instant::now()),
            Self::Focused => {}
        }
    }

    /// An editor, a shell or a suspend eats the focus reports we would have
    /// seen, so assume the user may have walked away.
    pub(super) fn on_resume(&mut self) {
        match self {
            Self::Focused => *self = Self::Unfocused,
            Self::Unproven { last_input } => *last_input = None,
            Self::Unfocused => {}
        }
    }
}

impl EventLoop<'_> {
    pub(super) fn emit_notifications(&mut self) {
        let Some(notifier) = &self.notifier else {
            return;
        };
        let mut selected = None;
        for rt in &mut self.sessions {
            let candidate = rt.app.notifications.reconcile(&SessionStatus::of(&rt.app));
            selected = select_notification(selected, candidate);
        }
        if let Some(notification) = selected.filter(|n| self.focus.allows(n))
            && let Err(error) = notifier.notify(&notification.message(), notification.reason())
        {
            warn!(notifier = ?notifier.notifier(), %error, "terminal notifications disabled after write failure");
            self.notifier = None;
        }
    }

    pub(super) fn emit_program_status(&mut self) {
        let Some(reporter) = &mut self.program_status else {
            return;
        };
        let focused = self.focused;
        let candidates = self.sessions.iter().enumerate().map(|(i, rt)| {
            let (state, msg) = rt.program_state();
            (state, i == focused, (rt.app.title(), msg))
        });
        let Some((state, (title, msg))) = select_program_status(candidates) else {
            return;
        };
        if let Err(error) = reporter.report(state, title, msg.as_deref()) {
            warn!(%error, "program status reporting disabled after write failure");
            self.program_status = None;
        }
    }

    pub(super) fn clear_program_status(&mut self) {
        if let Some(reporter) = &mut self.program_status
            && let Err(error) = reporter.clear()
        {
            warn!(%error, "failed to clear program status");
        }
    }

    pub(super) fn emit_program_resume(&mut self) {
        if let Some(reporter) = &mut self.program_resume {
            let tabs = self.sessions.iter().map(|rt| &rt.app);
            let tabs = tabs.map(|app| (app.has_content(), &app.state));
            let session = select_program_resume(tabs, self.focused);
            // `/cd` moves the whole process, but `state.cwd` only of its tab.
            let here = env::current_dir().ok();
            let session = session.map(|session| {
                let cwd = here.as_deref().unwrap_or(&session.cwd);
                (session.id, cwd.to_string_lossy())
            });
            reporter.report(session.as_ref().map(|(id, cwd)| (*id, &**cwd)));
        }
    }
}
