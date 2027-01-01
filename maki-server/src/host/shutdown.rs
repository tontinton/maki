//! How a process that exits leaves its host: nothing of a session may be
//! only in memory by then.

use std::collections::HashMap;
use std::io::{self, Write as _};
use std::time::Duration;

use futures::future::join_all;
use maki_agent::{SessionEndReason, SessionMailbox};
use maki_protocol::EndReason;
use maki_storage::id::MakiId;
use maki_storage::sessions::SAVE_FAILED;
use tokio::time::timeout;
use tracing::warn;

use super::{LocalHost, Request, WRITER_DRAIN, request, session_ref};
use crate::persist::{Draft, Recorder};

/// Room for a run to stop and then for the last write. `maki serve stop` and the relay
/// of maki-acp kill a process 45 seconds after they asked it to end, so this has to stay
/// below that with its [`LAST_TRY`].
pub const SHUTDOWN_LIMIT: Duration = WRITER_DRAIN.saturating_add(Duration::from_secs(5));

/// Each session that ended waited for its last write, so this is for one more try, and for
/// the last write of one that hung.
const LAST_TRY: Duration = Duration::from_secs(3);

/// What a host leaves behind.
pub struct Shutdown {
    /// A result no run read yet is only in the mailbox of its session, which goes with
    /// whoever holds it last. So a process that opens the sessions again on its next host
    /// keeps these until it did, and then the result starts its run there.
    pub mailboxes: Vec<SessionMailbox>,
    /// The input box of each session as whoever opens it next shows it, with what waited
    /// behind the draft. One without a message has no file that would have it.
    pub drafts: HashMap<MakiId, Draft>,
    /// Whether every session ended in time.
    pub all_ended: bool,
}

impl LocalHost {
    /// [`Self::shutdown`] and the end of the writer, for a process that goes with its one host.
    /// What no disk took is named on stderr. Returns whether every session ended in time.
    pub async fn end(&self) -> bool {
        let left = self.shutdown(SessionEndReason::Shutdown, SHUTDOWN_LIMIT);
        let all_ended = left.await.all_ended;
        for unsaved in self.writer.shutdown(LAST_TRY).await {
            // `eprintln!` would panic if whoever read it is gone too.
            let _ = writeln!(io::stderr(), "{SAVE_FAILED}{unsaved}");
        }
        all_ended
    }

    /// Ends every session and waits until each is on disk and its plugins
    /// heard `SessionEnd` with the reason `plugins`. Dropping the host ends them
    /// too, but nobody can wait for that.
    ///
    /// One that still hangs after `limit` is written as it is by then and let go of.
    /// Whatever it says from there on is stored nowhere, so the next host can open it.
    pub async fn shutdown(&self, plugins: SessionEndReason, limit: Duration) -> Shutdown {
        let sessions: Vec<_> = {
            let sessions = self.registry.sessions();
            let live = sessions.iter();
            live.map(|(id, hosted)| (id.clone(), hosted.clone()))
                .collect()
        };
        let ids = sessions.iter().filter_map(|(id, _)| session_ref(id).ok());
        let mailboxes = ids.filter_map(|session| SessionMailbox::open(session.id()).ok());
        let mailboxes = mailboxes.collect();
        let recorders = sessions.iter();
        let recorders = recorders.filter_map(|(_, hosted)| hosted.recorder.upgrade());
        let recorders: Vec<Recorder> = recorders.collect();
        let ends = sessions.iter().map(|(id, hosted)| {
            request(&hosted.requests, id, |reply| Request::Close {
                plugins,
                reason: EndReason::Shutdown,
                reply,
            })
        });
        let all_ended = timeout(limit, join_all(ends)).await.is_ok();
        if !all_ended {
            let hanging = self.registry.live();
            warn!(?hanging, ?limit, "sessions outlived the shutdown");
        }
        Shutdown {
            mailboxes,
            // One that hangs is written once more by this, and its driver has no say after
            // that.
            drafts: recorders.iter().filter_map(Recorder::let_go).collect(),
            all_ended,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use futures::future::join;
    use maki_agent::session::StoredSession;
    use maki_agent::tools::ToolRegistry;
    use maki_lua::{Interaction, PluginHost};
    use maki_protocol::{
        AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey, ExcludedTools,
        OpenSession, Policy, PromptInput, QuestionMode, Sequenced, SessionApi, SessionEvent,
        SessionId, StartConfig, Subscriber,
    };
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::time::{Instant, pause};

    use super::*;
    use crate::host::{HostParams, HostSettings, mint};
    use crate::lua::LuaHost;
    use crate::persist::{SAVE_FAILED_PREFIX, SAVE_RECOVERED, StorageWriter};
    use crate::testing::sessions::{block, hosts_fall_behind, hosts_go_on, log_in, unblock};
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch, local_host};

    const PLUGIN: &str = "shutdown-tests";
    const CLIENT: &str = "shutdown-tests";
    const PROMPT: &str = "go";
    const PARTIAL: &str = "half a reply";
    const HEARD_FILE: &str = "heard";
    const RELOAD_REASON: &str = "reload";
    const HANG_GUARD: Duration = Duration::from_secs(60 * 60);
    const SHORT_LIMIT: Duration = Duration::from_secs(3);
    const HELD_UP: &str = "a session that hangs held up the exit";
    const NOT_SAVED: &str = "a session is not on disk after the shutdown";
    const NOT_ENDED: &str = "a healthy session did not end in time";
    const HANG_UNTOLD: &str = "the shutdown does not say that a session hangs";
    const REPLY: &str = "a whole reply";
    const RESULT: &str = "the build finished";
    const RECEIPT: &str = "toolu_moved";
    const NOT_BLOCKED: &str = "the disk still works";
    /// The prompt and its answer, the result and what the model said to that.
    const WOKEN: usize = 4;
    const NOT_KEPT: &str = "what the last host had in memory is lost";
    const UNTOLD: &str = "a tab that just opened takes the session for idle";
    const CLOSED: &str = "a session of the next host takes no receipts";
    const DRAFT: &str = "half a thought";
    const HANGS_AT_THE_END: &str = r#"
-- Held, or the GC takes the callback and fails the wait.
local parked
maki.api.create_autocmd("SessionEnd", { callback = function()
  maki.async.await(1, function(done) parked = done end)
end })
"#;

    fn policy(background: BackgroundMode) -> Policy {
        Policy {
            background,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        }
    }

    async fn open(host: &LocalHost, cwd: &Path, background: BackgroundMode) -> (SessionId, Watch) {
        let open = OpenSession::New {
            id: None,
            cwd: cwd.to_path_buf(),
            policy: policy(background),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
        let watch = attach(host, &session).await;
        (session, watch)
    }

    fn resume(id: &SessionId) -> OpenSession {
        OpenSession::Resume {
            id: id.clone(),
            cwd: None,
            policy: policy(BackgroundMode::Wake),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        }
    }

    async fn attach(host: &LocalHost, session: &SessionId) -> Watch {
        let subscriber = Subscriber {
            asks: AskKinds {
                permission: true,
                ..AskKinds::default()
            },
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        Watch::attach(host, session, subscriber).await
    }

    async fn send(host: &LocalHost, watch: &Watch, command: Command) {
        let sent = host.send(&watch.id, CommandKey(mint()), command);
        sent.await.unwrap();
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: PROMPT.into(),
                images: Vec::new(),
            },
        }
    }

    /// A session whose model streamed [`PARTIAL`] and now says nothing.
    async fn streaming(host: &LocalHost, cwd: &Path) -> Watch {
        let (_, mut watch) = open(host, cwd, BackgroundMode::Blocking).await;
        send(host, &watch, prompt()).await;
        watch
            .find(|event| matches!(event.event, SessionEvent::MessageChunk { .. }).then_some(()))
            .await;
        watch
    }

    fn saved_replies(storage: &StateDir) -> usize {
        let stored = StoredSession::list_all(storage).expect(NOT_SAVED);
        let stored = stored.into_iter();
        stored
            .filter(|summary| {
                let session = StoredSession::load(summary.id, storage).expect(NOT_SAVED);
                let mut texts = session.messages().iter().map(|m| m.first_text_content());
                texts.any(|text| text.is_some_and(|text| text.starts_with(PARTIAL)))
            })
            .count()
    }

    #[tokio::test]
    async fn every_session_is_saved_and_its_plugins_hear_the_end() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let heard = cwd.path().join(HEARD_FILE);
        let source = format!(
            r#"maki.api.create_autocmd("SessionEnd", {{ callback = function(ev)
  maki.fs.append({heard:?}, ev.data.reason .. "\n")
end }})"#
        );
        let registry = Arc::new(ToolRegistry::new());
        let plugins = PluginHost::start(Arc::clone(&registry), Interaction::None, true).unwrap();
        plugins.load_source(PLUGIN, &source).unwrap();
        let provider = ScriptedProvider::new(vec![Turn::Stall(PARTIAL), Turn::Stall(PARTIAL)]);
        let stack = ScriptedStack::with_registry(provider, registry);
        let host = LocalHost::new(HostParams {
            lua: Some(LuaHost::shared(plugins.event_handle())),
            ..HostParams::new(Arc::new(stack), storage.clone())
        });
        let _first = streaming(&host, cwd.path()).await;
        let _second = streaming(&host, cwd.path()).await;

        let left = host.shutdown(SessionEndReason::Reload, SHUTDOWN_LIMIT);
        assert!(left.await.all_ended, "{NOT_ENDED}");

        assert_eq!(saved_replies(&storage), 2, "{NOT_SAVED}");
        let heard = fs::read_to_string(heard).unwrap();
        assert_eq!(
            heard.lines().collect::<Vec<_>>(),
            [RELOAD_REASON, RELOAD_REASON]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_hangs_holds_up_neither_the_others_nor_the_exit() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let provider = ScriptedProvider::new(vec![Turn::Stall(PARTIAL), Turn::Stall(PARTIAL)]);
        let host = local_host(provider, storage.clone(), HostSettings::default());
        let _hangs = streaming(&host, cwd.path()).await;
        hosts_fall_behind();
        let _healthy = streaming(&host, cwd.path()).await;
        let started = Instant::now();

        let left = host.shutdown(SessionEndReason::Shutdown, SHORT_LIMIT);
        let left = timeout(HANG_GUARD, left).await.expect(HELD_UP);

        assert!(!left.all_ended, "{HANG_UNTOLD}");
        assert!(started.elapsed() <= SHORT_LIMIT, "{HELD_UP}");
        assert_eq!(saved_replies(&storage), 1, "{NOT_SAVED}");
        hosts_go_on();
    }

    /// What outlives the hosts of one process, as over a `/reload`.
    struct Process {
        writer: Arc<StorageWriter>,
        storage: StateDir,
        cwd: TempDir,
        state: TempDir,
    }

    impl Process {
        fn new() -> Self {
            let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let storage = StateDir::from_path(state.path().to_path_buf());
            let writer = StorageWriter::new(storage.clone(), unbounded_channel().0);
            Self {
                writer: Arc::new(writer),
                storage,
                cwd,
                state,
            }
        }

        fn host(&self, script: Vec<Turn>) -> LocalHost {
            self.host_through(Some(Arc::clone(&self.writer)), script)
        }

        fn host_through(
            &self,
            writer: Option<Arc<StorageWriter>>,
            script: Vec<Turn>,
        ) -> LocalHost {
            let stack = ScriptedStack::new(ScriptedProvider::new(script));
            LocalHost::new(HostParams {
                is_tui: true,
                writer,
                ..HostParams::new(Arc::new(stack), self.storage.clone())
            })
        }

        /// The first write of a session starts its file, and cannot.
        fn block(&self, session: &SessionId) {
            let log = log_in(self.state.path(), session_ref(session).unwrap().id());
            assert!(block(&log), "{NOT_BLOCKED}");
        }

        fn unblock(&self, session: &SessionId) {
            unblock(&log_in(
                self.state.path(),
                session_ref(session).unwrap().id(),
            ));
        }

        fn is_stored(&self, session: &SessionId) -> bool {
            StoredSession::exists(session_ref(session).unwrap().id(), &self.storage)
        }
    }

    fn texts(watch: &Watch) -> Vec<Option<&str>> {
        let told = watch.view.root.transcript.iter();
        told.map(|told| told.message.first_text_content()).collect()
    }

    /// Without the writer it would be gone, or older, as its file is.
    #[tokio::test(start_paused = true)]
    async fn a_session_no_disk_took_opens_again_in_the_next_host() {
        let process = Process::new();
        let host = process.host(vec![Turn::Text(REPLY)]);
        let (session, mut watch) = open(&host, process.cwd.path(), BackgroundMode::Wake).await;
        process.block(&session);
        send(&host, &watch, prompt()).await;
        watch.run_ended().await;
        host.shutdown(SessionEndReason::Reload, SHUTDOWN_LIMIT)
            .await;
        assert!(!process.is_stored(&session), "{NOT_BLOCKED}");

        let host = process.host(Vec::new());
        host.open(resume(&session)).await.expect(NOT_KEPT);
        let watch = attach(&host, &session).await;
        assert_eq!(texts(&watch), [Some(PROMPT), Some(REPLY)], "{NOT_KEPT}");

        process.unblock(&session);
        host.close(session.clone()).await.unwrap();
        assert!(process.is_stored(&session), "{NOT_SAVED}");
    }

    /// Its last session ended long ago, as that of a `-p` has by then.
    #[test_case(false ; "by_its_end")]
    #[test_case(true ; "as_it_opens_again")]
    #[tokio::test(start_paused = true)]
    async fn a_host_has_what_no_disk_took(opens: bool) {
        let process = Process::new();
        let host = process.host_through(None, vec![Turn::Text(REPLY)]);
        let (session, mut watch) = open(&host, process.cwd.path(), BackgroundMode::Blocking).await;
        process.block(&session);
        send(&host, &watch, prompt()).await;
        watch.run_ended().await;
        host.close(session.clone()).await.unwrap();
        assert!(!process.is_stored(&session), "{NOT_BLOCKED}");

        if opens {
            host.open(resume(&session)).await.expect(NOT_KEPT);
            let watch = attach(&host, &session).await;
            assert_eq!(texts(&watch), [Some(PROMPT), Some(REPLY)], "{NOT_KEPT}");
        }
        process.unblock(&session);
        assert!(host.end().await, "{NOT_ENDED}");
        assert!(process.is_stored(&session), "{NOT_SAVED}");
    }

    /// A user far away reads it too.
    #[tokio::test(start_paused = true)]
    async fn a_failed_save_and_its_recovery_are_told_to_every_client() {
        let process = Process::new();
        let host = process.host(vec![Turn::Text(REPLY)]);
        let (session, mut first) = open(&host, process.cwd.path(), BackgroundMode::Wake).await;
        let mut second = attach(&host, &session).await;
        process.block(&session);
        send(&host, &first, prompt()).await;
        for watch in [&mut first, &mut second] {
            notice(watch, SAVE_FAILED_PREFIX).await;
        }
        process.unblock(&session);
        for watch in [&mut first, &mut second] {
            notice(watch, SAVE_RECOVERED).await;
        }
    }

    async fn notice(watch: &mut Watch, start: &str) {
        let heard = |told: &Sequenced| match &told.event {
            SessionEvent::Notice { text } => text.starts_with(start).then_some(()),
            _ => None,
        };
        watch.find(heard).await;
    }

    /// The next tab on it has nothing else to get it from.
    #[tokio::test(start_paused = true)]
    async fn a_blank_session_leaves_what_is_in_its_box() {
        let process = Process::new();
        let host = process.host(Vec::new());
        let (session, watch) = open(&host, process.cwd.path(), BackgroundMode::Wake).await;
        let draft = Command::SetDraft {
            text: DRAFT.into(),
            writers: None,
        };
        send(&host, &watch, draft).await;

        let left = host.shutdown(SessionEndReason::Reload, SHUTDOWN_LIMIT);
        let drafts = left.await.drafts;

        assert!(!process.is_stored(&session));
        let id = session_ref(&session).unwrap().id();
        assert_eq!(drafts[&id].text, DRAFT, "{NOT_KEPT}");
    }

    /// It is in no file, only in the mailbox.
    #[tokio::test(start_paused = true)]
    async fn a_result_nobody_read_wakes_the_session_in_the_next_host() {
        let process = Process::new();
        let host = process.host(vec![Turn::Text(REPLY)]);
        let (session, mut watch) = open(&host, process.cwd.path(), BackgroundMode::Wake).await;
        send(&host, &watch, prompt()).await;
        watch.run_ended().await;
        send(&host, &watch, Command::HoldWakes { on: true }).await;
        let id = session_ref(&session).unwrap().id();
        SessionMailbox::notify(id, RESULT.into(), None, true).unwrap();
        let left = host
            .shutdown(SessionEndReason::Reload, SHUTDOWN_LIMIT)
            .await;
        assert_eq!(left.mailboxes.len(), 1);

        let host = process.host(vec![Turn::Text(REPLY)]);
        host.open(resume(&session)).await.unwrap();
        drop(left);
        let mut watch = attach(&host, &session).await;
        assert!(watch.view.wakes, "{UNTOLD}");
        while watch.view.root.transcript.len() < WOKEN {
            watch.find(|_| Some(())).await;
        }
        let mailbox = SessionMailbox::open(id).unwrap();
        assert!(mailbox.track(RECEIPT), "{CLOSED}");
    }

    /// A handler has two seconds, so it holds up no driver for as long as a `/reload` waits.
    #[tokio::test]
    async fn a_plugin_that_hangs_costs_the_next_host_nothing() {
        let process = Process::new();
        let registry = Arc::new(ToolRegistry::new());
        let plugins = PluginHost::start(Arc::clone(&registry), Interaction::None, true).unwrap();
        plugins.load_source(PLUGIN, HANGS_AT_THE_END).unwrap();
        let provider = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
        let stack = ScriptedStack::with_registry(provider, registry);
        let host = LocalHost::new(HostParams {
            is_tui: true,
            lua: Some(LuaHost::shared(plugins.event_handle())),
            writer: Some(Arc::clone(&process.writer)),
            ..HostParams::new(Arc::new(stack), process.storage.clone())
        });
        let (session, mut watch) = open(&host, process.cwd.path(), BackgroundMode::Wake).await;
        send(&host, &watch, prompt()).await;
        watch.run_ended().await;

        // The handler is all there is to wait for from here on.
        pause();
        let left = host.shutdown(SessionEndReason::Reload, SHORT_LIMIT);
        assert!(left.await.all_ended, "{NOT_ENDED}");

        let next = process.host(Vec::new());
        next.open(resume(&session)).await.expect(NOT_KEPT);
        let watch = attach(&next, &session).await;
        assert_eq!(texts(&watch), [Some(PROMPT), Some(REPLY)], "{NOT_KEPT}");
    }

    /// It keeps neither its claim nor the word on its file.
    #[tokio::test(start_paused = true)]
    async fn a_session_that_hangs_opens_again_in_the_next_host() {
        let process = Process::new();
        let host = process.host(vec![Turn::Stall(PARTIAL)]);
        let (session, watch) = open(&host, process.cwd.path(), BackgroundMode::Wake).await;
        send(&host, &watch, prompt()).await;
        hosts_fall_behind();
        let left = host.shutdown(SessionEndReason::Reload, SHORT_LIMIT);
        assert!(!left.await.all_ended, "{HANG_UNTOLD}");

        let next = process.host(Vec::new());
        next.open(resume(&session)).await.expect(NOT_KEPT);
        let watch = attach(&next, &session).await;
        let prompts = texts(&watch).len() + usize::from(watch.view.draft.contains(PROMPT));
        assert_eq!(prompts, 1, "{NOT_KEPT}");
        hosts_go_on();
    }

    /// Its driver goes on once the next host has the session.
    #[tokio::test(start_paused = true)]
    async fn a_host_that_hung_ends_nothing_of_the_next_one() {
        let process = Process::new();
        let host = process.host(vec![Turn::Stall(PARTIAL)]);
        let (session, watch) = open(&host, process.cwd.path(), BackgroundMode::Wake).await;
        send(&host, &watch, prompt()).await;
        hosts_fall_behind();
        let left = host.shutdown(SessionEndReason::Reload, SHORT_LIMIT).await;
        assert!(!left.all_ended, "{HANG_UNTOLD}");
        let next = process.host(Vec::new());
        next.open(resume(&session)).await.expect(NOT_KEPT);

        hosts_go_on();
        let gone = host.shutdown(SessionEndReason::Reload, SHUTDOWN_LIMIT);
        assert!(gone.await.all_ended, "{NOT_ENDED}");

        let id = session_ref(&session).unwrap().id();
        let mailbox = SessionMailbox::open(id).unwrap();
        assert!(mailbox.track(RECEIPT), "{CLOSED}");
    }

    /// Whoever picks a session that he just left gets it whole.
    #[tokio::test(start_paused = true)]
    async fn an_open_waits_for_the_session_on_its_way_out() {
        let process = Process::new();
        let host = process.host(vec![Turn::Text(REPLY)]);
        let (session, mut watch) = open(&host, process.cwd.path(), BackgroundMode::Wake).await;
        send(&host, &watch, prompt()).await;
        watch.run_ended().await;

        let (closed, opened) = join(host.close(session.clone()), host.open(resume(&session))).await;
        closed.unwrap();
        opened.unwrap();
        let watch = attach(&host, &session).await;
        assert_eq!(texts(&watch), [Some(PROMPT), Some(REPLY)]);
    }
}
