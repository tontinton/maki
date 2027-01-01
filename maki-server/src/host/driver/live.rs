//! What a listing says a session is at, which whoever restarts or stops its
//! process goes by.

use maki_protocol::{LiveState, SessionSummary, SessionView, ThreadView};

use super::{Driver, Lifecycle};

impl Driver {
    /// The fold's word, but never `Idle` ahead of a run no event told of yet: one
    /// that was handed over, one that waits for a rewind, or one that a result
    /// wakes in a session that ends after its background work.
    fn live_state(&self) -> LiveState {
        match self.log.view.state() {
            LiveState::Idle if self.is_due() || self.is_ending() => LiveState::Running,
            state => state,
        }
    }

    pub(in crate::host) fn summary(&self) -> SessionSummary {
        SessionSummary {
            id: self.session.clone(),
            cwd: self.cwd.clone(),
            title: self.log.view.title.clone(),
            updated_at: Some(self.log.updated_at()),
            state: Some(self.live_state()),
            needs_input: self.router.needs_input(),
        }
    }

    fn is_due(&self) -> bool {
        let waits = !self.hand.rewinds.is_empty() || !self.log.view.queue.is_empty();
        waits || self.hand.dispatched.is_some()
    }

    fn is_ending(&self) -> bool {
        let is_last = self.input_ended || matches!(self.lifecycle, Lifecycle::Finishing { .. });
        is_last && self.log.view.background.is_empty()
    }

    /// Whether work is lost, or never happens, if the process ends now. This is the
    /// whole list, see [`LocalHost::is_busy`].
    ///
    /// [`LocalHost::is_busy`]: crate::host::LocalHost::is_busy
    pub(in crate::host) fn is_busy(&self) -> bool {
        self.is_ending() || self.is_at_work()
    }

    /// The same without the end of the session, which plugins hear of by itself.
    pub(super) fn is_at_work(&self) -> bool {
        // A run, a prompt or a rewind that waits, and a `!`.
        self.log.view.state() != LiveState::Idle
            || self.is_due()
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
    use std::time::Duration;

    use futures::future::join;
    use maki_protocol::{
        Ask, AskId, AskKinds, BackgroundMode, BackgroundTask, CancelTarget, ClientInfo, ClientKind,
        Command, CommandKey, Cursor, CursorSide, ExcludedTools, ListFilter, OpenSession,
        PendingAsk, Policy, PromptInput, QuestionMode, SessionApi, SessionEvent, SessionId,
        StartConfig, Subscriber, ToolCallId, ToolStatus,
    };
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::sleep;

    use super::*;
    use crate::host::{HostSettings, LocalHost, mint};
    use crate::testing::{Turn, Watch, scripted_host};

    const CLIENT: &str = "live-tests";
    const REPLY: &str = "done";
    const STALLED: &str = "still thinking";
    const UNSEEN: &str = "work the session was handed is listed as idle";
    const STAYED: &str = "a session that nobody needs holds its memory and its lock";
    const CUT_OFF: &str = "a session ended under its work or its client";
    /// The paused clock moves on only once nothing else can.
    const A_WHILE: Duration = Duration::from_secs(60);

    fn ask() -> PendingAsk {
        PendingAsk {
            id: AskId(CLIENT.into()),
            ask: Ask::Auth {
                provider: CLIENT.into(),
            },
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

    async fn live(host: &LocalHost) -> Vec<SessionSummary> {
        let filter = ListFilter {
            live_only: true,
            ..ListFilter::default()
        };
        host.list(filter).await.unwrap()
    }

    async fn listed(host: &LocalHost) -> Option<LiveState> {
        live(host).await[0].state.clone()
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Blocking,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        }
    }

    async fn opened(host: &LocalHost, cwd: &TempDir) -> (SessionId, Watch) {
        let open = OpenSession::New {
            id: None,
            cwd: cwd.path().to_path_buf(),
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
        let watch = attach(host, &session).await;
        (session, watch)
    }

    async fn attach(host: &LocalHost, session: &SessionId) -> Watch {
        let subscriber = Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        Watch::attach(host, session, subscriber).await
    }

    fn ends_left() -> HostSettings {
        HostSettings {
            ends_left: true,
            ..HostSettings::default()
        }
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            },
        }
    }

    /// Whoever holds the ack may go by the listing: the prompt is queued, and its run
    /// opens only once the agent takes it.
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

    /// On a host whose clients come back, and with another client there, it stays.
    #[test_case(ends_left(), false, 0 ; "the_last_one")]
    #[test_case(ends_left(), true, 1 ; "one_of_two")]
    #[test_case(HostSettings::default(), false, 1 ; "on_a_host_they_come_back_to")]
    #[tokio::test(start_paused = true)]
    async fn a_session_without_work_ends_as_its_client_leaves(
        settings: HostSettings,
        has_another: bool,
        left: usize,
    ) {
        let (host, _state) = scripted_host(Vec::new(), settings);
        let cwd = TempDir::new().unwrap();
        let (session, watch) = opened(&host, &cwd).await;
        let mut another = None;
        if has_another {
            another = Some(attach(&host, &session).await);
        }
        sleep(A_WHILE).await;
        assert_eq!(live(&host).await.len(), 1, "{CUT_OFF}");

        host.detach(&watch.id).await.unwrap();
        sleep(A_WHILE).await;
        assert_eq!(live(&host).await.len(), left, "{STAYED}");
        drop(another);
    }

    /// What it was asked for goes on behind another tab: a run, and a prompt that waits.
    #[tokio::test(start_paused = true)]
    async fn a_session_all_left_ends_with_its_work() {
        let script = vec![Turn::Stall(STALLED), Turn::Stall(STALLED)];
        let (host, _state) = scripted_host(script, ends_left());
        let cwd = TempDir::new().unwrap();
        let (session, mut watch) = opened(&host, &cwd).await;
        for _ in 0..2 {
            let sent = host.send(&watch.id, CommandKey(mint()), prompt());
            sent.await.unwrap();
        }
        let streams = |told: &SessionEvent| matches!(told, SessionEvent::MessageChunk { .. });
        watch.find(|told| streams(&told.event).then_some(())).await;
        host.detach(&watch.id).await.unwrap();
        sleep(A_WHILE).await;
        assert_eq!(live(&host).await.len(), 1, "{CUT_OFF}");

        let watch = attach(&host, &session).await;
        let target = CancelTarget::All;
        let sent = host.send(&watch.id, CommandKey(mint()), Command::Cancel { target });
        sent.await.unwrap();
        host.detach(&watch.id).await.unwrap();
        sleep(A_WHILE).await;
        assert!(live(&host).await.is_empty(), "{STAYED}");
    }

    /// He picks the session he just left, before it is gone or while it goes.
    #[tokio::test(start_paused = true)]
    async fn who_comes_back_at_once_finds_the_session() {
        let (host, _state) = scripted_host(vec![Turn::Text(REPLY)], ends_left());
        let cwd = TempDir::new().unwrap();
        let (session, mut watch) = opened(&host, &cwd).await;
        let sent = host.send(&watch.id, CommandKey(mint()), prompt());
        sent.await.unwrap();
        watch.run_ended().await;
        let said = watch.view.root.transcript.len();
        host.detach(&watch.id).await.unwrap();

        let resume = OpenSession::Resume {
            id: session.clone(),
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        host.open(resume).await.unwrap();
        sleep(A_WHILE).await;
        let watch = attach(&host, &session).await;
        assert_eq!(watch.view.root.transcript.len(), said);
    }
}
