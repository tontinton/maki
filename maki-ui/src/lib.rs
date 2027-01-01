//! Single-threaded ratatui event loop; the agent runs on tokio tasks off the UI thread.
//! `RemoteTab` bundles all channels to a tab's session on its host. `dispatch()` processes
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
pub use components::Needs;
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
pub use app::host::{OwnHost, PluginEnds};
pub use app::session::policy as tab_policy;
mod backend;
mod event_loop;
mod input;
mod present;
mod terminal;
mod terminal_image;

use std::collections::HashMap;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::eyre;
use futures::future::{join_all, try_join_all};
use maki_lua::PackPlan;
use maki_protocol::{SessionInfo, StartConfig};
#[cfg(test)]
use maki_server::persist::Taken;
// The host's writer, under the name the tabs have always used for it.
use maki_server::persist::{self as storage_writer, Draft};
#[cfg(test)]
use maki_storage::StateDir;
use maki_storage::id::MakiId;
#[cfg(test)]
use maki_storage::sessions::{SessionClaim, SessionError};

use self::event_loop::{EventLoop, FirstTab};

/// The tabs keep their own name, but the type is the same one the drivers
/// persist, by construction rather than by coincidence.
pub use maki_agent::session::StoredSession as AppSession;

/// A session for a tab to attach, with the right to write it. Only the model of the tabs still
/// hands over whole sessions. Any other tab has its host open one.
#[cfg(test)]
pub(crate) struct OpenSession {
    pub session: AppSession,
    pub claim: SessionClaim,
    /// Whether its file has the session as it is. If not, the host writes it as the tab
    /// opens it.
    pub is_on_disk: bool,
}

#[cfg(test)]
impl From<Taken> for OpenSession {
    fn from(taken: Taken) -> Self {
        Self {
            session: Arc::unwrap_or_clone(taken.session),
            claim: taken.claim,
            is_on_disk: taken.is_on_disk,
        }
    }
}

#[cfg(test)]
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
        Ok(Self {
            session,
            claim,
            is_on_disk: true,
        })
    }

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

/// A session its host opened under [`tab_policy`], for a tab to show.
pub struct OpenedTab {
    pub session: SessionInfo,
    /// What its input box starts with, if the host does not know it.
    pub draft: Option<Draft>,
    /// Prompts to send at once.
    pub waiting: Vec<String>,
}

impl From<SessionInfo> for OpenedTab {
    /// The box starts with what the host kept of it.
    fn from(session: SessionInfo) -> Self {
        Self {
            session,
            draft: None,
            waiting: Vec::new(),
        }
    }
}

/// What opens a tab again once the host of its session went, as at a `/reload`. A session
/// with messages comes back from its file. One without has none, so this is all there is.
pub struct TabLeft {
    pub id: MakiId,
    pub cwd: PathBuf,
    pub config: StartConfig,
    /// The input box.
    pub draft: Draft,
    /// The user has a reason to open it again. A run may have started with no message told
    /// yet.
    pub is_worth_a_return: bool,
}

impl TabLeft {
    /// Takes the input box of its session out of `drafts`, as the host of it left them. Only
    /// that knows which prompts never ran, and no file has those of a session without a
    /// message.
    pub fn keep_draft(&mut self, drafts: &mut HashMap<MakiId, Draft>) {
        if let Some(draft) = drafts.remove(&self.id) {
            self.draft = draft;
        }
    }
}

/// How a UI ended. Its sessions did not.
pub struct LeftUi {
    /// Every tab, in order.
    pub tabs: Vec<TabLeft>,
    pub focused: usize,
    /// What never got to the host, one line each.
    pub unsent: Vec<String>,
    /// Why it ended, or what broke it.
    pub exit: Result<Exit>,
}

impl LeftUi {
    /// The tabs the user has a reason to open again, the one on screen first.
    pub fn worth_a_return(&self) -> impl Iterator<Item = &TabLeft> {
        let on_screen = self.focused.min(self.tabs.len());
        let (ahead, rest) = self.tabs.split_at(on_screen);
        let tabs = rest.iter().take(1).chain(ahead);
        let tabs = tabs.chain(rest.iter().skip(1));
        tabs.filter(|tab| tab.is_worth_a_return)
    }
}

/// What the user wants next.
pub enum Exit {
    /// The shell, with this exit code.
    Quit(i32),
    /// The same tabs on a new host and plugins, with these packages if he changed any.
    Reload(Option<PackPlan>),
}

/// Width of the controlling terminal, if any. Answers even when stdout is
/// redirected, so callers that care gate on [`std::io::IsTerminal`].
pub fn terminal_width() -> Option<u16> {
    crossterm::terminal::size().ok().map(|(w, _)| w)
}

pub use event_loop::EventLoopParams;
pub use terminal::set_resume_token;

/// Leaves the plain terminal alone until each tab has its session, so the user can read why
/// one has none. Ends no session: whoever made the host does, if it is of this process.
pub async fn run(mut params: EventLoopParams, initial_prompt: Option<String>) -> Result<LeftUi> {
    let tabs = mem::take(&mut params.tabs).into_iter();
    let open = |tab| FirstTab::open(Arc::clone(&params.host), Arc::clone(&params.link), tab);
    let Ok(opened) = params.stop.race(try_join_all(tabs.map(open))).await else {
        return Ok(LeftUi {
            tabs: Vec::new(),
            focused: 0,
            unsent: Vec::new(),
            exit: Ok(Exit::Quit(0)),
        });
    };
    let opened = opened.map_err(|error| eyre!(error.describe(&params.host.info())))?;
    if params.own_host.is_none() {
        // Not sooner, as another host decides how long the user looks at the plain terminal, and
        // he may have typed a password for it.
        tty_probe::forget_typed();
    }
    let (_guard, mut terminal) = match terminal::TerminalGuard::init(params.max_log_bytes) {
        Ok(entered) => entered,
        Err(error) => {
            // Or a host that goes on would wait for this client to come back.
            join_all(opened.into_iter().map(FirstTab::leave)).await;
            return Err(error);
        }
    };
    color_compat::init();
    appearance::init(params.ui_config.theme.as_ref());
    terminal::detect_ctrl_h();
    let el = EventLoop::new(&mut terminal, params, opened).await?;
    let left = el.run(initial_prompt).await;
    // Nothing is going to ask for a file list after the last frame, and a walk
    // of a large tree has no business burning cores through teardown.
    maki_agent::cancel_walks();
    Ok(left)
}
