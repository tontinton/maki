//! One tab: a session on screen and the way to it.

use std::future::Future;
use std::sync::Arc;

use color_eyre::Result;
use maki_protocol::{ApiError, Draft, HostLink, LinkState, SessionApi, SessionEvent};
use maki_providers::ModelError;
use maki_storage::id::MakiId;
use tokio_util::task::AbortOnDropHandle;

use super::notify::blocked_kind;
use super::open::{Reopened, open_again};
use crate::TabLeft;
use crate::agent::shared_queue::Asked;
use crate::agent::{HostUpdate, Left, RemoteTab};
use crate::app::next::UNSENT_DRAFT;
use crate::app::{App, SessionStatus};
use crate::components::Action;
use crate::reopen::Lives;
use crate::terminal::ProgramState;

const GOES_ON: &str = "The session goes on there. Press Enter to connect again";
pub(super) const IS_OVER: &str = "The session is over";
const STARTS_ANOTHER: &str = "/new starts another";

/// One tab: the UI state of a session and the way to it, whichever host runs it.
pub(super) struct Tab {
    pub(super) app: App,
    pub(super) end: RemoteTab,
    /// The prompts its host never got, and if that ended all it took along. The user sees them
    /// in the chat, and once the session is over also as maki exits.
    pub(super) unsent: Vec<String>,
    /// Looks up the model a login in this tab lands on. A pick made meanwhile
    /// in the same tab drops it.
    pub(super) login: Option<AbortOnDropHandle<Result<String, ModelError>>>,
    /// The next host is asked for the session, as its own ended.
    pub(super) reopening: Option<AbortOnDropHandle<Reopened>>,
    pub(super) lives: Lives,
}

/// What comes behind a tab that goes.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Behind {
    /// Nothing that would open its session again.
    Nobody,
    /// The end of this process.
    TheEnd,
    /// The next host and UI of this process.
    NextHost,
    /// The next UI, see [`Exit::Redial`].
    NextUi,
}

impl Behind {
    /// Results wait for the next one then, or the end of this one would cut the runs they start.
    fn ends_host(self) -> bool {
        matches!(self, Self::TheEnd | Self::NextHost)
    }

    fn has_next_tab(self) -> bool {
        matches!(self, Self::NextHost | Self::NextUi)
    }
}

impl Tab {
    pub(super) fn new(app: App, end: RemoteTab) -> Self {
        Self {
            app,
            end,
            unsent: Vec::new(),
            login: None,
            reopening: None,
            lives: Lives::default(),
        }
    }

    pub(super) fn id(&self) -> MakiId {
        self.app.state.id
    }

    /// The tab hears no more of the session, and read all it heard.
    pub(super) fn has_ended(&self) -> bool {
        self.end.is_finished() && self.end.host_rx.is_empty()
    }

    pub(super) fn program_state(&self) -> (ProgramState, Option<String>) {
        match &SessionStatus::of(&self.app) {
            SessionStatus::NeedsInput(attention) => (
                ProgramState::Blocked(blocked_kind(attention)),
                Some(attention.message()),
            ),
            SessionStatus::Working => (ProgramState::Working, None),
            SessionStatus::Idle => (
                self.app.notifications.outcome.unwrap_or(ProgramState::Idle),
                None,
            ),
        }
    }

    pub(super) fn follow(&mut self, update: HostUpdate) -> Vec<Action> {
        let notes = self.app.queue.tab.notes(&update, self.app.told());
        let (is_of_a_prompt, item) = match &update {
            HostUpdate::Answered(Asked::Item(item), _) => (true, Some(item.clone())),
            HostUpdate::Session(told) => {
                let drops = matches!(told.event, SessionEvent::ItemDropped { .. });
                (drops, None)
            }
            HostUpdate::Over(_) => (true, None),
            _ => (false, None),
        };
        if is_of_a_prompt {
            for note in &notes {
                self.app.show_lost(note);
            }
        }
        let actions = self.app.take_in(update);
        // One that the box gets is told with that.
        let is_kept = item.is_some_and(|item| self.end.queue.is_undelivered(&item));
        // The chat of a tab whose host ended goes with it.
        if (is_of_a_prompt || self.end.starts_over()) && !is_kept {
            self.unsent.extend(notes);
        }
        actions
    }

    /// The host ended, and the next one is asked for the session, as the next UI does after a
    /// `/reload`. Until it has that the tab stays as it was, with its box and what it sent.
    pub(super) fn reopen(&mut self, host: Arc<dyn SessionApi>, way: Arc<dyn HostLink>) {
        self.app.awaits_reopen();
        let left = TabLeft {
            // The user may type on meanwhile.
            draft: Draft::default(),
            ..self.app.tab_left()
        };
        let reopening = tokio::spawn(open_again(host, way, left, self.lives));
        self.reopening = Some(AbortOnDropHandle::new(reopening));
    }

    /// The way to the host is gone, and the box gets the prompts that never went it.
    pub(super) fn take_undelivered(&mut self) {
        let undelivered = self.end.queue.take_undelivered();
        if !undelivered.is_empty() {
            self.app.take_back(undelivered);
        }
    }

    /// What went with the host before, each thing once.
    pub(super) fn tell_lost(&mut self, notes: impl Iterator<Item = String>) {
        self.unsent = notes.collect();
        self.unsent.dedup();
        for note in &self.unsent {
            self.app.show_lost(note);
        }
    }

    /// The tab goes, and its session goes on. Returns what opens it again, and once its host
    /// heard all the tab had to say, what the user has to hear. What is `behind` has to tell him
    /// of the rest.
    pub(super) fn leave(mut self, behind: Behind) -> (TabLeft, impl Future<Output = Vec<String>>) {
        self.app.stay();
        self.take_undelivered();
        let Self {
            mut app,
            end,
            unsent,
            ..
        } = self;
        if behind.ends_host() {
            end.host_ends();
            end.queue.sync_hold(true);
        }
        let is_over = app.is_over() || end.starts_over();
        app.leave();
        let mut tab = app.tab_left();
        let draft = match behind.has_next_tab() {
            true => {
                let unrun = app.take_unrun();
                tab.input = Some(app.input_left(unrun));
                String::new()
            }
            false => tab.draft.text.clone(),
        };
        let told = app.into_told();
        let heard = async move {
            let Left {
                notes,
                is_told,
                is_overwritten,
            } = end.leave(told).await;
            let shown = unsent.into_iter().filter(|_| is_over);
            let is_there = is_told && !is_overwritten;
            let draft = Some(draft).filter(|draft| !is_there && !draft.is_empty());
            let draft = draft.map(|draft| format!("{UNSENT_DRAFT}: {draft}"));
            shown.chain(notes).chain(draft).collect()
        };
        (tab, heard)
    }
}

/// Why a tab on `host` hears no more of its session, which `told` says if anything does.
pub(super) fn why_over(host: Option<&str>, link: &LinkState, told: Option<&str>) -> String {
    match link {
        LinkState::Gone(ApiError::Transport { message }) => {
            format!("{}. {GOES_ON}", message.trim_end_matches('.'))
        }
        LinkState::Gone(error) => format!("{error}. {GOES_ON}"),
        LinkState::Up | LinkState::Down { .. } => {
            let on = host.map(|host| format!(" on {host}")).unwrap_or_default();
            let why = told.map(|why| format!(": {why}")).unwrap_or_default();
            format!("{IS_OVER}{on}{why}. {STARTS_ANOTHER}")
        }
    }
}
