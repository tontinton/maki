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
pub use components::Reach;
pub use components::command::{BUILTIN_COMMANDS, BuiltinCommand, PluginAccess, SUBMITS_PROMPT};
pub use components::keybindings;
mod highlight;
pub use highlight::{highlight_ansi, highlight_for_clients};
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
pub use app::elsewhere::policy as remote_policy;
mod backend;
mod event_loop;
mod input;
mod present;
mod terminal;
mod terminal_image;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use color_eyre::Result;
use color_eyre::eyre::eyre;
use maki_acp::RemoteHost;
use maki_agent::{CancelToken, SessionMailbox};
use maki_config::UiConfig;
use maki_lua::PackPlan;
use maki_protocol::{SessionApi, SessionInfo};
// The host's writer, under the name the tabs have always used for it.
use maki_server::persist as storage_writer;
use maki_server::persist::Taken;
use maki_storage::id::MakiId;
use maki_storage::sessions::{SAVE_FAILED, SessionClaim, SessionError};
use maki_storage::{StateDir, blocking, eprintln};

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
pub use terminal::set_resume_token;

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

/// Of the `unsaved` sessions those nobody writes any more. If the process `goes_on`, its next
/// generation has those of the `tabs` in memory and saves them, or names them in the end.
fn lost(unsaved: Vec<MakiId>, tabs: &[OpenSession], goes_on: bool) -> Vec<MakiId> {
    let is_kept = |id: &MakiId| goes_on && tabs.iter().any(|tab| tab.session.id == *id);
    unsaved.into_iter().filter(|id| !is_kept(id)).collect()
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
    let goes_on = matches!(
        exit,
        components::ExitRequest::Reload | components::ExitRequest::Pack(_)
    );
    for id in lost(unsaved, &tabs, goes_on) {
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

/// What the TUI on a session of another host starts from.
pub struct RemoteParams {
    pub host: Arc<RemoteHost>,
    /// The host, as the status bar names it.
    pub name: String,
    /// The first tab's. The host opened it under [`remote_policy`].
    pub session: SessionInfo,
    /// The user passed `--yolo`, which the host ignores for a session that was open.
    pub asked_yolo: bool,
    /// What the user passed as `--model`, which such a session ignores too.
    pub asked_model: Option<String>,
    /// See [`EventLoopParams::startup_alert`].
    pub startup_alert: Option<String>,
    /// Of this machine, for what is of no session, like the theme.
    pub storage: StateDir,
    pub ui_config: UiConfig,
    pub input_history_size: usize,
    /// See [`EventLoopParams::max_log_bytes`].
    pub max_log_bytes: u64,
    /// Quits as the user does.
    pub stop: CancelToken,
}

/// How the TUI on another host ended. Its sessions did not.
pub struct LeftRemote {
    /// Those with something in them or at work, the one on screen first. Each with the
    /// folder the host runs it in.
    pub sessions: Vec<(MakiId, PathBuf)>,
    /// What never got to the host, one line each.
    pub unsent: Vec<String>,
    pub result: Result<()>,
}

/// Leaves the plain terminal alone until the first tab has its session, so the user can read
/// why it has none.
pub async fn run_remote(
    params: RemoteParams,
    initial_prompt: Option<String>,
) -> Result<LeftRemote> {
    let host = Arc::clone(&params.host);
    let SessionInfo { id, cwd, .. } = params.session.clone();
    let opening = agent::RemoteTab::open(Arc::clone(&host) as _, host, id, cwd);
    let Ok(opened) = params.stop.race(opening).await else {
        return Ok(LeftRemote {
            sessions: Vec::new(),
            unsent: Vec::new(),
            result: Ok(()),
        });
    };
    let (tab, view) = opened.map_err(|error| eyre!(error.describe(&params.host.info())))?;
    // Not sooner, as the host decides how long the user looks at the plain terminal.
    tty_probe::forget_typed();
    let (_guard, mut terminal) = match terminal::TerminalGuard::init(params.max_log_bytes) {
        Ok(entered) => entered,
        Err(error) => {
            // Or the host would wait for this client to come back.
            tab.leave().await;
            return Err(error);
        }
    };
    color_compat::init();
    appearance::init(params.ui_config.theme.as_ref());
    terminal::detect_ctrl_h();
    let el = event_loop::EventLoop::there(&mut terminal, params, (tab, view)).await?;
    Ok(el.run_there(initial_prompt).await)
}

#[cfg(test)]
mod tests {
    use maki_server::testing::sessions::state_dir;
    use test_case::test_case;

    use super::*;

    const SPEC: &str = "anthropic/claude-sonnet-4-5";
    const CWD: &str = "/project";

    /// A line on stderr that a reload leaves is read at the quit, when all is saved by then.
    #[test_case(true, 1 ; "a_reload_goes_on_with_its_tabs")]
    #[test_case(false, 2 ; "a_quit_loses_them_all")]
    fn only_a_session_nobody_saves_any_more_is_named(goes_on: bool, named: usize) {
        let state = state_dir();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let tabs = [OpenSession::fresh(SPEC, CWD, &storage)];
        let left = MakiId::generate();
        let named_ones = lost(vec![tabs[0].session.id, left], &tabs, goes_on);
        assert_eq!(named_ones.len(), named);
        assert!(named_ones.contains(&left));
    }
}
