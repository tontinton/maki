//! When a host that nobody watches may go. A wrong `false` ends somebody's work.

use futures::future::join_all;

use super::driver::Driver;
use super::{COMMANDS_MAX, LocalHost};

impl LocalHost {
    /// Whether any session has a run, a prompt that waits, an ask, a `!`, a terminal, a
    /// background task or a result that is about to start a run, or what the disk refused is only
    /// in memory. A result that waits for a
    /// prompt counts only while a client is there, or a host nobody comes back to would stay for
    /// good. One that does not answer keeps the caller waiting, so a session that hangs never
    /// looks idle.
    pub async fn is_busy(&self) -> bool {
        if !self.unsaved().is_empty() {
            return true;
        }
        let sessions = self.registry.sessions().clone();
        let sessions = sessions.values();
        let are_busy = sessions.map(|hosted| hosted.look(Driver::is_busy));
        // One that ended meanwhile is saved, or its writer has it.
        join_all(are_busy).await.contains(&Ok(true)) || self.registry.terminals.is_any_open()
    }

    /// The titles of the sessions that the disk refused, and that would go with the host. Their
    /// writer goes on trying.
    pub fn unsaved(&self) -> Vec<String> {
        self.writer.refused()
    }

    /// Whether the host may go now. A disk that works again takes what it refused before that is
    /// said, and one that hangs keeps the caller waiting. Then the host takes no command any more, so no run starts
    /// between this answer and the end of the process.
    pub async fn leave_if_idle(&self) -> bool {
        // Those on their way are with their sessions by then, which answer in order.
        let commands = self.commands.acquire_many(COMMANDS_MAX).await;
        self.writer.flush().await;
        let is_idle = !self.is_busy().await;
        if is_idle && let Ok(commands) = commands {
            commands.forget();
        }
        is_idle
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::pin::pin;
    use std::time::Duration;

    use futures::poll;
    use maki_agent::SessionMailbox;
    #[cfg(unix)]
    use maki_protocol::ShellUpdate;
    use maki_protocol::{
        AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey, ExcludedTools,
        OpenSession, Policy, PromptInput, QuestionMode, SessionApi, SessionEvent, SessionId,
        StartConfig, Subscriber, SubscriptionId,
    };
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::timeout;

    use super::*;
    use crate::host::{HostSettings, mint, session_ref};
    use crate::persist::SAVE_FAILED_PREFIX;
    use crate::testing::sessions::{block, log_in, unblock};
    use crate::testing::{Turn, Watch, guarded_call, scripted_host};

    const CLIENT: &str = "busy-tests";
    const REPLY: &str = "done";
    const RESULT: &str = "the build finished";
    const GUARDED: &str = "toolu_guarded";
    #[cfg(unix)]
    const HANGS: &str = "sleep 1000";
    const TAKEN_FOR_IDLE: &str = "the host would end somebody's work";
    const NOT_BLOCKED: &str = "the disk still works";
    const NEVER_IDLE: &str = "the host would stay for good";
    const TAKEN_BY_A_LEAVING_HOST: &str = "a host on its way out took a prompt";
    /// Free on the paused clock.
    const HANG_GUARD: Duration = Duration::from_secs(60 * 60);

    async fn open(host: &LocalHost, cwd: &Path) -> (SessionId, Watch) {
        open_with(host, cwd, BackgroundMode::Wake).await
    }

    async fn open_with(
        host: &LocalHost,
        cwd: &Path,
        background: BackgroundMode,
    ) -> (SessionId, Watch) {
        let open = OpenSession::New {
            id: None,
            cwd: cwd.to_path_buf(),
            policy: Policy {
                background,
                questions: QuestionMode::Excluded,
                tools: ExcludedTools::default(),
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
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
        let watch = Watch::attach(host, &session, subscriber).await;
        (session, watch)
    }

    async fn send(host: &LocalHost, to: &SubscriptionId, command: Command) {
        let sent = host.send(to, CommandKey(mint()), command);
        sent.await.unwrap();
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            },
        }
    }

    fn started(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::RunStarted { .. })
    }

    fn asked(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::Ask { .. })
    }

    #[test_case(Turn::Stall(REPLY), started ; "a_run")]
    #[test_case(guarded_call(GUARDED), asked ; "an_ask")]
    #[tokio::test]
    async fn a_run_keeps_the_host_up(turn: Turn, is_there: fn(&SessionEvent) -> bool) {
        let (host, _state) = scripted_host(vec![turn], HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (_, mut watch) = open(&host, cwd.path()).await;
        assert!(!host.is_busy().await, "{NEVER_IDLE}");

        send(&host, &watch.id, prompt()).await;
        assert!(host.is_busy().await, "{TAKEN_FOR_IDLE}");
        watch.find(|told| is_there(&told.event).then_some(())).await;

        assert!(host.is_busy().await, "{TAKEN_FOR_IDLE}");
    }

    #[tokio::test]
    async fn a_session_that_is_done_does_not() {
        let (host, _state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (_, mut watch) = open(&host, cwd.path()).await;
        send(&host, &watch.id, prompt()).await;
        watch.run_ended().await;
        assert!(!host.is_busy().await, "{NEVER_IDLE}");
    }

    /// Its session is only in memory, also once nobody has it open any more.
    #[tokio::test(start_paused = true)]
    async fn a_session_the_disk_refused_keeps_the_host_up_until_it_is_saved() {
        let (host, state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (session, mut watch) = open(&host, cwd.path()).await;
        let log = log_in(state.path(), session_ref(&session).unwrap().id());
        assert!(block(&log), "{NOT_BLOCKED}");
        send(&host, &watch.id, prompt()).await;
        let failed = |event: &SessionEvent| matches!(event, SessionEvent::Notice { text } if text.starts_with(SAVE_FAILED_PREFIX));
        watch.find(|told| failed(&told.event).then_some(())).await;
        assert!(!host.leave_if_idle().await, "{TAKEN_FOR_IDLE}");

        host.close(session).await.unwrap();
        assert!(!host.leave_if_idle().await, "{TAKEN_FOR_IDLE}");
        assert_eq!(host.unsaved(), [REPLY]);

        unblock(&log);
        assert!(host.leave_if_idle().await, "{NEVER_IDLE}");
        assert!(host.unsaved().is_empty(), "{NEVER_IDLE}");
    }

    /// The prompt comes between the look and the end. Its run would be cut off.
    #[tokio::test(start_paused = true)]
    async fn a_host_that_leaves_takes_no_prompt() {
        let (host, _state) = scripted_host(vec![Turn::Stall(REPLY)], HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (_, watch) = open(&host, cwd.path()).await;
        let mut leaving = pin!(host.leave_if_idle());
        assert!(poll!(&mut leaving).is_pending());
        let mut sent = pin!(host.send(&watch.id, CommandKey(mint()), prompt()));
        assert!(poll!(&mut sent).is_pending());

        assert!(leaving.await, "{NEVER_IDLE}");

        let taken = timeout(HANG_GUARD, sent).await;
        assert!(taken.is_err(), "{TAKEN_BY_A_LEAVING_HOST}: {taken:?}");
        assert!(!host.is_busy().await, "{TAKEN_BY_A_LEAVING_HOST}");
    }

    /// The prompt was there first, so the host stays and goes on taking commands.
    #[tokio::test]
    async fn a_host_at_work_does_not_leave() {
        let (host, _state) = scripted_host(vec![Turn::Stall(REPLY)], HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (_, watch) = open(&host, cwd.path()).await;
        let mut sent = pin!(host.send(&watch.id, CommandKey(mint()), prompt()));
        assert!(poll!(&mut sent).is_pending());

        assert!(!host.leave_if_idle().await, "{TAKEN_FOR_IDLE}");

        sent.await.unwrap();
        send(&host, &watch.id, Command::HoldWakes { on: true }).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_command_keeps_the_host_up() {
        let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (_, mut watch) = open(&host, cwd.path()).await;
        let shell = Command::Shell {
            command: HANGS.into(),
            hide_from_model: false,
        };
        send(&host, &watch.id, shell).await;
        let is_started = |event: &SessionEvent| {
            let started = |update: &_| matches!(update, ShellUpdate::Started { .. });
            matches!(event, SessionEvent::Shell { update, .. } if started(update))
        };
        if !watch.view.shells.iter().any(|shell| shell.ended.is_none()) {
            watch
                .find(|told| is_started(&told.event).then_some(()))
                .await;
        }
        assert!(host.is_busy().await, "{TAKEN_FOR_IDLE}");
    }

    /// Once the client left the next prompt may never come. The model hears at the next open
    /// that the result is lost.
    #[tokio::test]
    async fn a_result_that_waits_for_a_prompt_keeps_the_host_up_for_a_client() {
        let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (session, watch) = open_with(&host, cwd.path(), BackgroundMode::Detached).await;
        let id = session_ref(&session).unwrap().id();
        SessionMailbox::notify(id, RESULT.into(), None, true).unwrap();
        assert!(host.is_busy().await, "{TAKEN_FOR_IDLE}");
        host.detach(&watch.id).await.unwrap();
        assert!(!host.is_busy().await, "{NEVER_IDLE}");
    }

    #[tokio::test]
    async fn a_host_goes_once_its_results_are_read() {
        let (host, _state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (session, mut watch) = open(&host, cwd.path()).await;
        let id = session_ref(&session).unwrap().id();
        SessionMailbox::notify(id, RESULT.into(), None, true).unwrap();
        assert!(host.is_busy().await, "{TAKEN_FOR_IDLE}");
        watch.run_ended().await;
        assert!(!host.is_busy().await, "{NEVER_IDLE}");
    }

    #[tokio::test]
    async fn a_held_wake_keeps_the_host_up() {
        let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
        let cwd = TempDir::new().unwrap();
        let (session, watch) = open(&host, cwd.path()).await;
        send(&host, &watch.id, Command::HoldWakes { on: true }).await;
        let id = session_ref(&session).unwrap().id();
        SessionMailbox::notify(id, RESULT.into(), None, true).unwrap();
        assert!(host.is_busy().await, "{TAKEN_FOR_IDLE}");
    }
}
