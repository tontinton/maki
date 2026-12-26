//! What a listing says a session is at, which whoever restarts or stops its
//! process goes by.

use maki_protocol::LiveState;

use super::{Driver, Lifecycle};

impl Driver {
    /// The fold's word, but never `Idle` ahead of a run no event told of yet: one
    /// that was handed over, one that waits for a rewind, or one that a result
    /// wakes in a session that ends after its background work.
    pub(super) fn live_state(&self) -> LiveState {
        let view = &self.log.view;
        let is_due = !self.rewinds.is_empty() || !view.queue.is_empty() && !self.held_for_trust();
        let is_ending =
            matches!(self.lifecycle, Lifecycle::Finishing { .. }) && view.background.is_empty();
        match view.state() {
            LiveState::Idle if self.dispatched.is_some() || is_due || is_ending => {
                LiveState::Running
            }
            state => state,
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::future::join;
    use maki_protocol::{
        AskKinds, Attendance, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey, Cursor,
        CursorSide, ExcludedTools, ListFilter, OpenSession, Policy, PromptInput, QuestionMode,
        SessionApi, SessionId, StartConfig, Subscriber, UiSupport,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::host::{HostSettings, LocalHost, mint};
    use crate::testing::{Turn, Watch, scripted_host};

    const CLIENT: &str = "live-tests";
    const REPLY: &str = "done";
    const STALLED: &str = "still thinking";
    const UNSEEN: &str = "work the session was handed is listed as idle";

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
            ui: UiSupport::default(),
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
