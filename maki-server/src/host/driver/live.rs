//! What a listing says a session is at, which whoever restarts or stops its
//! process goes by.

use maki_protocol::{LiveState, SessionView, ThreadView};

use super::{Driver, Lifecycle};

impl Driver {
    /// The fold's word, but never `Idle` ahead of a run no event told of yet: one
    /// that was handed over, one that waits for a rewind, or one that a result
    /// wakes in a session that ends after its background work.
    pub(super) fn live_state(&self) -> LiveState {
        let view = &self.log.view;
        let is_due = !self.rewinds.is_empty() || !view.queue.is_empty();
        let is_ending =
            matches!(self.lifecycle, Lifecycle::Finishing { .. }) && view.background.is_empty();
        match view.state() {
            LiveState::Idle if self.dispatched.is_some() || is_due || is_ending => {
                LiveState::Running
            }
            state => state,
        }
    }

    /// Whether work is lost, or never happens, if the process ends now. This is the
    /// whole list, see [`LocalHost::is_busy`].
    ///
    /// [`LocalHost::is_busy`]: crate::host::LocalHost::is_busy
    pub(super) fn is_busy(&self) -> bool {
        // A run, a prompt or a rewind that waits, and a `!`.
        self.live_state() != LiveState::Idle
            || !self.shells.is_idle()
            || has_work(&self.log.view)
            || self.has_wake()
            || self.has_unread_result()
    }

    /// One that waits for a prompt is lost with the process. It counts while a client is
    /// there to send one, or `maki trust add` would end the host under an open editor.
    fn has_unread_result(&self) -> bool {
        let is_attended = !self.log.clients().is_empty();
        let runtime = self.runtime().filter(|_| is_attended);
        runtime.is_some_and(|runtime| runtime.mailbox().backlog().wake)
    }
}

/// What goes on although no run of the root does: an ask, a task in the background like
/// a dev server, and a subagent of a plugin with its own.
fn has_work(view: &SessionView) -> bool {
    let works = |child: &ThreadView| {
        child.runs.last().is_some_and(|run| run.ended.is_none())
            || child.calls.values().any(|state| state.call.backgrounded)
    };
    !view.asks.is_empty() || !view.background.is_empty() || view.children.values().any(works)
}

#[cfg(test)]
mod tests {
    use futures::future::join;
    use maki_protocol::{
        Ask, AskId, AskKinds, Attendance, BackgroundMode, BackgroundTask, ClientInfo, ClientKind,
        Command, CommandKey, Cursor, CursorSide, ExcludedTools, ListFilter, OpenSession,
        PendingAsk, Policy, PromptInput, QuestionMode, SessionApi, SessionId, StartConfig,
        Subscriber, ToolCallId, ToolStatus,
    };
    use serde_json::Value;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::host::{HostSettings, LocalHost, mint};
    use crate::testing::{Turn, Watch, scripted_host};

    const CLIENT: &str = "live-tests";
    const REPLY: &str = "done";
    const STALLED: &str = "still thinking";
    const UNSEEN: &str = "work the session was handed is listed as idle";

    fn ask() -> PendingAsk {
        PendingAsk {
            id: AskId(CLIENT.into()),
            ask: Ask::Unknown(Value::Null),
            origin: None,
        }
    }

    fn task() -> BackgroundTask {
        BackgroundTask {
            call: ToolCallId(CLIENT.into()),
            tool: CLIENT.into(),
            name: CLIENT.into(),
            status: ToolStatus::Running,
            started_at: 0,
        }
    }

    /// With no run of the root, each by itself.
    #[test_case(|_| {}, false ; "nothing")]
    #[test_case(|view| view.asks.push(ask()), true ; "an_ask_of_a_subagent")]
    #[test_case(|view| view.background.push(task()), true ; "a_dev_server")]
    fn work_goes_on_without_a_run(add: fn(&mut SessionView), expected: bool) {
        let mut view = SessionView::default();
        add(&mut view);
        assert_eq!(view.state(), LiveState::Idle);
        assert_eq!(has_work(&view), expected);
    }

    async fn listed(host: &LocalHost) -> Option<LiveState> {
        let filter = ListFilter {
            live_only: true,
            ..ListFilter::default()
        };
        host.list(filter).await.unwrap()[0].state.clone()
    }

    async fn opened(host: &LocalHost, cwd: &TempDir) -> (SessionId, Watch) {
        let open = OpenSession::New {
            id: None,
            cwd: cwd.path().to_path_buf(),
            policy: Policy {
                background: BackgroundMode::Blocking,
                questions: QuestionMode::Excluded,
                tools: ExcludedTools::default(),
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
        let subscriber = Subscriber {
            attendance: Attendance::Interactive,
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        let watch = Watch::attach(host, &session, subscriber).await;
        (session, watch)
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            },
        }
    }

    /// Whoever holds the ack may go by the listing: the prompt is no longer in the
    /// queue, and its run opens only once the agent takes it.
    #[tokio::test]
    async fn an_acked_prompt_is_never_listed_as_idle() {
        let (host, _state) = scripted_host(vec![Turn::Stall(STALLED)], HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (_, watch) = opened(&host, &cwd).await;
        assert_eq!(listed(&host).await, Some(LiveState::Idle));
        let sent = host.send(&watch.id, CommandKey(mint()), prompt());
        // The driver takes both before the agent does anything.
        let (sent, state) = join(sent, listed(&host)).await;
        sent.unwrap();
        assert_eq!(state, Some(LiveState::Running), "{UNSEEN}");
    }

    #[tokio::test]
    async fn an_acked_rewind_is_never_listed_as_idle() {
        let (host, _state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (_, mut watch) = opened(&host, &cwd).await;
        let sent = host.send(&watch.id, CommandKey(mint()), prompt());
        sent.await.unwrap();
        watch.run_ended().await;
        let to = Cursor {
            message: watch.view.root.transcript[0].id.clone(),
            side: CursorSide::Before,
        };
        let sent = host.send(&watch.id, CommandKey(mint()), Command::Rewind { to });
        let (sent, state) = join(sent, listed(&host)).await;
        sent.unwrap();
        assert_eq!(state, Some(LiveState::Running), "{UNSEEN}");
    }

    /// It runs what its background work still wakes, and tells of no run until then.
    #[tokio::test]
    async fn a_session_on_its_way_out_is_never_listed_as_idle() {
        let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (_, watch) = opened(&host, &cwd).await;
        let sent = host.send(&watch.id, CommandKey(mint()), Command::EndInput);
        let (sent, state) = join(sent, listed(&host)).await;
        sent.unwrap();
        assert_eq!(state, Some(LiveState::Running), "{UNSEEN}");
    }
}
