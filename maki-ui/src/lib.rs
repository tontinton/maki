//! Single-threaded ratatui event loop; the agent runs on tokio tasks off the UI thread.
//! `TabSession` bundles all channels to a tab's session on the host. `dispatch()` processes
//! `Action`s returned by `App::update()`. Scroll and drag events are coalesced from
//! the queue to avoid jank.

#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod animation;
pub mod app;
mod appearance;
#[doc(hidden)]
pub mod bench_support;
pub mod chat;
mod clipboard;
mod clock;
mod color_compat;
mod components;
mod decor_worker;
pub use components::command::{BUILTIN_COMMANDS, BuiltinCommand, PluginAccess, SUBMITS_PROMPT};
pub use components::keybindings;
mod highlight;
pub use highlight::highlight_ansi;
pub mod image;
mod markdown;
pub use markdown::text_to_lines;
mod render_worker;
pub mod repaint;
mod selection;
pub mod splash;
mod text_buffer;
mod theme;
mod trust_card;
mod tty_probe;
pub use theme::BUNDLED_THEMES;
pub use trust_card::ask_trust;
pub mod update;
pub mod wrap;

mod agent;
mod backend;
mod event_loop;
mod input;
mod present;
mod terminal;
mod terminal_image;

use std::sync::Arc;
use std::time::Instant;

use color_eyre::Result;
use maki_agent::SessionMailbox;
use maki_agent::session::StoreError;
use maki_lua::PackPlan;
// The host's writer, under the name the tabs have always used for it.
use maki_server::persist as storage_writer;
use maki_server::persist::Taken;
use maki_storage::StateDir;
use maki_storage::blocking;
use maki_storage::id::MakiId;
use maki_storage::sessions::{SAVE_FAILED, SessionClaim, SessionError};

/// The tabs keep their own name, but the type is the same one the drivers
/// persist, by construction rather than by coincidence.
pub use maki_agent::session::StoredSession as AppSession;

/// A session for a tab to open, with the right to write it. Kept as one value so a
/// tab never gets a session without its claim. The host of the tab takes the claim,
/// and a `/reload` gets it back with the session.
pub struct OpenSession {
    pub session: AppSession,
    pub claim: SessionClaim,
    /// Whether its file has the session as it is. If not, the host writes it as the tab
    /// opens it.
    pub is_on_disk: bool,
}

/// The generation before had it open.
impl From<Taken> for OpenSession {
    fn from(taken: Taken) -> Self {
        Self {
            session: Arc::unwrap_or_clone(taken.session),
            claim: taken.claim,
            is_on_disk: taken.is_on_disk,
        }
    }
}

/// An [`OpenSession`] without the session, for its host.
#[derive(Debug)]
pub struct Claimed {
    pub(crate) claim: SessionClaim,
    pub(crate) is_on_disk: bool,
}

impl OpenSession {
    pub fn fresh(model_spec: &str, cwd: &str, storage: &StateDir) -> Self {
        let claim = SessionClaim::fresh(storage);
        let mut session = AppSession::new(model_spec, cwd);
        session.id = claim.id();
        Self {
            session,
            claim,
            is_on_disk: false,
        }
    }

    pub fn load(id: MakiId, storage: &StateDir) -> Result<Self, SessionError> {
        let (session, claim) = AppSession::claim_and_load(id, storage)?;
        Ok(Self::loaded(session, claim))
    }

    /// One a user opens from its file. `maki -c` goes on with it even if he only looks
    /// at it, and then nothing else of it is written.
    pub fn loaded(session: AppSession, claim: SessionClaim) -> Self {
        if let Err(error) = claim.note_opened(&session.cwd) {
            tracing::warn!(%error, session_id = %session.id, "`-c` opens another session");
        }
        Self {
            session,
            claim,
            is_on_disk: true,
        }
    }

    pub(crate) fn split(self) -> (AppSession, Claimed) {
        let Self {
            session,
            claim,
            is_on_disk,
        } = self;
        (session, Claimed { claim, is_on_disk })
    }

    /// [`Self::load`] with a busy claim waited out on the tokio timer. The
    /// parse is CPU work, so it still goes to the blocking pool.
    pub(crate) async fn load_async(id: MakiId, storage: StateDir) -> Result<Self, SessionError> {
        let claim = SessionClaim::acquire_async(id, &storage).await?;
        blocking(move || {
            let session = AppSession::load_claimed(&claim, &storage)?;
            Ok(Self::loaded(session, claim))
        })
        .await
    }

    /// For a session no tab opens. The host stores it, and the write lands
    /// before this returns, so a caller told the id already finds it in a
    /// listing.
    pub(crate) fn store(self, storage: &StateDir) -> Result<MakiId, StoreError> {
        storage_writer::store_unopened(self.session, &self.claim, storage)
    }
}

#[cfg(test)]
impl OpenSession {
    /// For sessions a test built by hand. Production code claims before it
    /// reads, see [`Self::load`].
    pub(crate) fn claimed(session: AppSession, storage: &StateDir) -> Self {
        let claim = SessionClaim::acquire(session.id, storage).expect("a session no test holds");
        Self {
            session,
            claim,
            is_on_disk: false,
        }
    }
}

/// Width of the controlling terminal, if any. Answers even when stdout is
/// redirected, so callers that care gate on [`std::io::IsTerminal`].
pub fn terminal_width() -> Option<u16> {
    crossterm::terminal::size().ok().map(|(w, _)| w)
}

pub use event_loop::EventLoopParams;

/// How a UI generation ended. On `Reload`, each tab carries its in-memory
/// session so the caller reopens everything without re-reading from disk, and
/// its claim, so no other process can take the session while the UI rebuilds,
/// and their mailboxes, which go back in as `EventLoopParams::handed_over`.
pub enum RunOutcome {
    Exit {
        session_id: Option<MakiId>,
        code: i32,
    },
    Reload {
        tabs: Vec<OpenSession>,
        focused: usize,
        pack: Option<PackPlan>,
        mailboxes: Vec<SessionMailbox>,
    },
}

pub async fn run(params: EventLoopParams, initial_prompt: Option<String>) -> Result<RunOutcome> {
    let report = {
        let (_guard, mut terminal) = terminal::TerminalGuard::init(params.max_log_bytes)?;
        color_compat::init();
        appearance::init(params.ui_config.theme.as_ref());
        terminal::detect_ctrl_h();
        let el = event_loop::EventLoop::new(&mut terminal, params).await?;
        el.run(initial_prompt).await?
    };
    // Nothing is going to ask for a file list after the last frame, and a walk
    // of a large tree has no business burning cores through teardown.
    maki_agent::cancel_walks();
    let event_loop::ShutdownReport {
        exit,
        tabs,
        focused,
        unsaved,
        mailboxes,
    } = report;
    for id in unsaved {
        eprintln!("{SAVE_FAILED}{id}");
    }
    Ok(match exit {
        components::ExitRequest::Reload => RunOutcome::Reload {
            tabs,
            focused,
            pack: None,
            mailboxes,
        },
        components::ExitRequest::Pack(request) => RunOutcome::Reload {
            tabs,
            focused,
            pack: Some(request),
            mailboxes,
        },
        exit => {
            let session_id = tabs
                .get(focused)
                .filter(|tab| app::session_has_content(&tab.session))
                .map(|tab| tab.session.id);
            let started = Instant::now();
            drop(tabs);
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "session buffers dropped"
            );
            RunOutcome::Exit {
                session_id,
                code: exit.code(),
            }
        }
    })
}
