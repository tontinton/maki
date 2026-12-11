//! Single-threaded ratatui event loop; the agent runs on tokio tasks off the UI thread.
//! `AgentHandles` bundles all channels to the agent. `dispatch()` processes
//! `Action`s returned by `App::update()`. Scroll and drag events are coalesced from
//! the queue to avoid jank.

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
mod storage_writer;
mod text_buffer;
mod theme;
mod trust_card;
mod tty_probe;
pub use theme::BUNDLED_THEMES;
pub use trust_card::ask_trust;
pub mod update;
pub mod wrap;

mod agent;
mod event_loop;
mod input;
mod present;
mod terminal;
mod terminal_image;

use std::time::Instant;

use color_eyre::Result;
use maki_agent::SessionMailbox;
use maki_agent::session::{StoreError, message_tool_ids, save_new};
use maki_lua::PackPlan;
use maki_storage::StateDir;
use maki_storage::blocking;
use maki_storage::id::MakiId;
use maki_storage::sessions::{SAVE_FAILED, SessionClaim, SessionError};

/// The tabs keep their own name, but the type is the same one the drivers
/// persist, by construction rather than by coincidence.
pub use maki_agent::session::StoredSession as AppSession;

/// A session a tab has open, with the right to write it. Kept as one value so a
/// tab never gets a session without its claim, and the claim follows the
/// session across `/reload` and into every snapshot the storage writer queues.
pub struct OpenSession {
    pub session: AppSession,
    pub claim: SessionClaim,
}

impl OpenSession {
    pub fn fresh(model_spec: &str, cwd: &str, storage: &StateDir) -> Self {
        let claim = SessionClaim::fresh(storage);
        let mut session = AppSession::new(model_spec, cwd);
        session.id = claim.id();
        Self { session, claim }
    }

    /// A tab opening a stored session starts fresh on top of it: records its
    /// transcript no longer reaches are parked in an archive window and dropped
    /// from the log, so a session that survived many compactions stops carrying
    /// all of them through every read and rewrite. See [`AppSession::prune_at_open`].
    pub fn load(id: MakiId, storage: &StateDir) -> Result<Self, SessionError> {
        let (mut session, claim) = AppSession::claim_and_load(id, storage)?;
        session.prune_at_open(&claim, storage, message_tool_ids);
        Ok(Self { session, claim })
    }

    /// [`Self::load`] with a busy claim waited out on the tokio timer. The
    /// parse is CPU work, so it still goes to the blocking pool.
    pub(crate) async fn load_async(id: MakiId, storage: StateDir) -> Result<Self, SessionError> {
        let claim = SessionClaim::acquire_async(id, &storage).await?;
        blocking(move || {
            let mut session = AppSession::load_claimed(&claim, &storage)?;
            session.prune_at_open(&claim, &storage, message_tool_ids);
            Ok(Self { session, claim })
        })
        .await
    }

    /// For a session no tab opens. The write lands before this returns, so a
    /// caller told the id already finds it in a listing.
    pub(crate) fn store(self, storage: &StateDir) -> Result<MakiId, StoreError> {
        save_new(self.session, &self.claim, storage)
    }
}

#[cfg(test)]
impl OpenSession {
    /// For sessions a test built by hand. Production code claims before it
    /// reads, see [`Self::load`].
    pub(crate) fn claimed(session: AppSession, storage: &StateDir) -> Self {
        let claim = SessionClaim::acquire(session.id, storage).expect("a session no test holds");
        Self { session, claim }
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::time::SystemTime;

    use maki_agent::ToolOutput;
    use maki_providers::{ContentBlock, Message, Role};
    use maki_storage::sessions::{SESSIONS_DIR, SealedBy};
    use tempfile::TempDir;

    use super::*;

    const MODEL: &str = "test/model";
    const CWD: &str = "/tmp/tab";
    const DEAD_TASK: &str = "task-no-message-names";
    const LIVE_TASK: &str = "task-a-message-names";

    fn storage(tmp: &TempDir) -> StateDir {
        StateDir::from_path(tmp.path().to_path_buf())
    }

    fn log_state(tmp: &TempDir, id: MakiId) -> (Vec<u8>, SystemTime) {
        let path = tmp.path().join(SESSIONS_DIR).join(format!("{id}.jsonl"));
        (
            fs::read(&path).unwrap(),
            fs::metadata(&path).unwrap().modified().unwrap(),
        )
    }

    /// A turn that called `task`, which is what keeps its transcript reachable.
    fn call(task: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(task, "task", serde_json::json!({}))],
            ..Default::default()
        }
    }

    /// A stored session whose log holds a transcript no message names any more,
    /// which is what a summary leaves behind, beside one a message still names.
    fn stored_with_a_dead_task(tmp: &TempDir, named: &str) -> MakiId {
        let mut session = AppSession::new(MODEL, CWD);
        for task in [DEAD_TASK, LIVE_TASK] {
            session.set_subagent_messages(
                task.into(),
                vec![Message::user("working".into())],
                message_tool_ids,
            );
            session.insert_tool_output(task.into(), Arc::new(ToolOutput::Plain("out".into())));
        }
        session.push_message(call(named));
        let id = session.id;
        let claim = SessionClaim::acquire(id, &storage(tmp)).expect("a session no test holds");
        session.save(&claim, &storage(tmp)).unwrap();
        id
    }

    /// A tab opening a session starts fresh on top of it: the log gets its
    /// archive name first, so what is dropped stays readable as an archived
    /// window, and the live log comes back holding only what still renders.
    #[test]
    fn opening_a_tab_prunes_the_log_and_parks_what_it_drops() {
        let tmp = TempDir::new().unwrap();
        let storage = storage(&tmp);
        let id = stored_with_a_dead_task(&tmp, LIVE_TASK);

        let tab = OpenSession::load(id, &storage).expect("the session opens");

        assert!(tab.session.subagent_messages().contains_key(LIVE_TASK));
        assert!(!tab.session.subagent_messages().contains_key(DEAD_TASK));
        let windows = AppSession::archive_windows(id, &storage);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].sealed_by, SealedBy::Pruning);
        let parked = AppSession::archive(id, windows[0].seq, &storage)
            .unwrap()
            .expect("the window is parked");
        assert!(
            parked.subagent_messages().contains_key(DEAD_TASK),
            "the dropped transcript still answers through its window"
        );
        let stored = AppSession::load(id, &storage).unwrap();
        assert!(
            stored.subagent_messages().contains_key(LIVE_TASK)
                && !stored.subagent_messages().contains_key(DEAD_TASK),
            "the live log keeps the messages and only the records they reach"
        );
    }

    /// The usual case is a session with nothing to prune. Opening it then writes
    /// no bytes at all, so a long resume of a big log costs one parse.
    #[test]
    fn opening_a_clean_tab_touches_no_bytes() {
        let tmp = TempDir::new().unwrap();
        let storage = storage(&tmp);
        let id = stored_with_a_dead_task(&tmp, LIVE_TASK);
        drop(OpenSession::load(id, &storage).expect("the pruning open"));
        let before = log_state(&tmp, id);

        let tab = OpenSession::load(id, &storage).expect("the clean open");

        assert_eq!(
            log_state(&tmp, id),
            before,
            "opening a session that holds nothing unreachable writes nothing"
        );
        drop(tab);
        assert_eq!(
            AppSession::archive_windows(id, &storage).len(),
            1,
            "and parks no second window while it is at it"
        );
    }
}
