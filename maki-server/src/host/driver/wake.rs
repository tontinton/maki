//! The runs nobody sent: one a background result wakes, and the compaction a
//! plugin asked for. The user goes first, so they wait for all the user has
//! under way, and for any client that holds them.

use std::future::pending;

use maki_agent::headless::{SessionInput, batch_key};
use maki_agent::{AgentInput, CompactTrigger, InputId, SessionMailbox};
use maki_protocol::{Ask, QueueItemId, RunCause, SessionEvent};
use tracing::info;

use super::{Dispatch, Driver, Joining};
use crate::host::{agent_mode, mint};

impl Driver {
    /// Where a wake may come from now. `None` while the session starts no run by
    /// itself.
    pub(super) fn waking_mailbox(&self) -> Option<SessionMailbox> {
        let mailbox = self.wake_source()?;
        // A subagent parked on a login keeps nobody else waiting.
        let mut asks = self.log.view.asks.iter();
        let is_waited_for = asks.any(|pending| !matches!(pending.ask, Ask::Auth { .. }));
        let is_free = self.is_idle()
            && self.log.view.queue.is_empty()
            && !is_waited_for
            && self.reads.is_empty()
            && !self.log.wakes_are_held()
            && !self.steering.closed();
        is_free.then(|| mailbox.clone())
    }

    /// Where something may become due that no client was told of. A form or an ask puts its
    /// run off and not the word of it, or a client that closes the form would take the
    /// session for idle.
    pub(super) fn untold_mailbox(&self) -> Option<SessionMailbox> {
        let is_told = self.log.view.wakes || self.root_running();
        self.wake_source().filter(|_| !is_told).cloned()
    }

    /// `None` once the session starts no run by itself any more.
    fn wake_source(&self) -> Option<&SessionMailbox> {
        let may_run = self.wakes && !self.input_ended && !self.events_ended;
        let runtime = self.runtime().filter(|_| may_run)?;
        Some(runtime.mailbox())
    }

    /// Whether a result will start a run by itself, once nothing puts that off, or a
    /// plugin's compaction will. A run on its way may have read it already, and clears what
    /// was said as it starts. So until then nobody takes the session for idle.
    pub(super) fn has_wake(&self) -> bool {
        let is_said = self.log.view.wakes;
        let dispatched = self.dispatched.as_ref();
        dispatched.is_some_and(|dispatch| is_said || dispatch.cause == RunCause::Wake)
            || self.wake_source().is_some_and(SessionMailbox::is_due)
    }

    /// Tells the clients if [`Self::has_wake`] changed. An open run may still read
    /// the result, so of one it is enough to say it ahead of its end.
    pub(super) fn tell_wakes(&mut self) {
        let wakes = self.has_wake();
        if wakes != self.log.view.wakes {
            let tasks = self.log.view.background.clone();
            self.log
                .publish(None, None, SessionEvent::Background { tasks, wakes });
        }
    }

    /// Starts the compaction a plugin asked for, or else the run of a wake. Each is
    /// claimed only as it is handed over, so a session that closes meanwhile claims
    /// nothing.
    pub(super) fn start_wake(&mut self) {
        let workflow = self.defaults.workflow;
        let compaction = self.hand_from_mailbox(|mailbox| {
            let trigger = CompactTrigger::Requested(mailbox.take_compact()?);
            Some(SessionInput::Compaction { trigger, workflow })
        });
        if let Some(input) = compaction {
            let item = QueueItemId(mint());
            self.started_alone(input, RunCause::Compact { item }, Joining::Closed);
            return;
        }
        // The host never keeps a mode it cannot run. If it did, this must not
        // try again forever.
        let Ok(mode) = agent_mode(&self.mode()) else {
            self.wakes = false;
            return;
        };
        // What its user types joins the run, as if the user had sent it.
        let mut clients = self.log.clients().iter();
        let user = clients
            .find(|client| client.subscriber.asks.permission)
            .map(|client| client.id.clone());
        let source = self.source(user.as_ref());
        let input =
            AgentInput::from_defaults(String::new(), mode, Vec::new(), self.defaults, source);
        let key = batch_key(&input).map(|key| (user, key));
        let woken = self
            .hand_from_mailbox(|mailbox| mailbox.claim_wake().then(|| SessionInput::Woken(input)));
        if let Some(input) = woken {
            info!(session = %self.session, "a background result starts a run");
            self.started_alone(input, RunCause::Wake, Joining::Open(key));
        }
    }

    /// The session ends, maybe under a run that has yet to read the result it was woken
    /// for, as while it waits for an MCP server. Then whoever takes the mailbox over
    /// starts one again. Not for a run that a client stopped, see [`Self::end_wake`].
    pub(super) fn give_back_wake(&self) {
        self.with_own_mailbox(SessionMailbox::give_back_wake);
    }

    /// The run in flight is over or cut, and with it the wake it may be of.
    pub(super) fn end_wake(&self) {
        self.with_own_mailbox(SessionMailbox::end_wake);
    }

    /// A client stopped all before the run of what is due could start.
    pub(super) fn drop_due(&self) {
        if self.wake_source().is_some() {
            self.with_own_mailbox(SessionMailbox::drop_due);
        }
    }

    /// Not once a frontend [withdrew] from the session, which gives the wake back itself.
    /// By the time this host hears of the end, the next one may have claimed it.
    ///
    /// [withdrew]: crate::host::LocalSession::withdraw
    fn with_own_mailbox(&self, act: impl FnOnce(&SessionMailbox)) {
        if let Some(runtime) = self.runtime() {
            self.steering.while_open(|| act(runtime.mailbox()));
        }
    }

    /// `None` when `take` finds nothing or the session takes nothing any more.
    fn hand_from_mailbox(
        &self,
        take: impl FnOnce(&SessionMailbox) -> Option<SessionInput>,
    ) -> Option<InputId> {
        let runtime = self.runtime()?;
        let send = || {
            runtime
                .send(take(runtime.mailbox()).ok_or(())?)
                .map_err(drop)
        };
        self.steering.hand_over(Vec::new(), send)?.ok()
    }

    fn started_alone(&mut self, input: InputId, cause: RunCause, joining: Joining) {
        self.joining = joining;
        self.dispatched = Some(Dispatch {
            input,
            cause,
            by: None,
            unshown: 0,
        });
    }
}

pub(super) async fn due(mailbox: Option<&SessionMailbox>) {
    match mailbox {
        Some(mailbox) => mailbox.due().await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use futures::{FutureExt, StreamExt};
    use maki_agent::headless::Connector;
    use maki_agent::tools::ToolRegistry;
    use maki_agent::{BackgroundNotice, TaskEnd};
    use maki_protocol::{
        AskKinds, BackgroundMode, CancelTarget, ClientInfo, ClientKind, Command, CommandKey,
        ConfigChange, Cursor, CursorSide, ExcludedTools, OpenSession, Policy, PromptInput,
        QuestionMode, RunOutcome, SessionApi, SessionId, SessionView, StartConfig,
        SubscribeRequest, Subscriber, Subscription,
    };
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{AgentError, Model, Timeouts};
    use maki_storage::StateDir;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::host::{HostParams, LocalHost, session_ref};
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn};

    const CLIENT: &str = "wake-tests";
    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const THIRD: &str = "k-3";
    const FOURTH: &str = "k-4";
    const PROMPT: &str = "go on";
    const REPLY: &str = "done";
    const RESULT: &str = "the build finished";
    const CALL: &str = "toolu_build";
    const TOOL: &str = "build";
    const REFUSED: &str = "no credits";
    /// Its provider never connects.
    const UNREACHABLE: &str = "anthropic/claude-opus-4-6";
    /// Its provider never answers.
    const HANGS: &str = "anthropic/claude-sonnet-4-5";
    /// The paused clock moves on only once nothing else can.
    const A_WHILE: Duration = Duration::from_secs(1);
    /// Too short for anything a clock has the host do.
    const A_TICK: Duration = Duration::from_millis(1);
    const ONCE: &str = "the model reads a result once";
    const UNSAID: &str = "the session reads as idle ahead of a woken run";

    /// A client of a session that wakes, and all it folded.
    struct Client {
        host: LocalHost,
        session: SessionId,
        subscription: Subscription,
        view: SessionView,
    }

    impl Client {
        async fn open(host: LocalHost, cwd: &Path) -> Self {
            let open = OpenSession::New {
                id: None,
                cwd: cwd.to_path_buf(),
                policy: Policy {
                    background: BackgroundMode::Wake,
                    questions: QuestionMode::Excluded,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = host.open(open).await.unwrap().id;
            let subscription = Self::subscribe(&host, &session).await;
            Self {
                host,
                session,
                subscription,
                view: SessionView::default(),
            }
        }

        async fn subscribe(host: &LocalHost, session: &SessionId) -> Subscription {
            let asks = AskKinds {
                permission: true,
                ..AskKinds::default()
            };
            let request = SubscribeRequest {
                session: session.clone(),
                subscriber: Subscriber {
                    asks,
                    client: ClientInfo {
                        name: CLIENT.into(),
                        version: CLIENT.into(),
                        kind: ClientKind::Tui,
                    },
                },
                resume: None,
                rebind: None,
            };
            host.subscribe(request).await.unwrap()
        }

        fn notify(&self) {
            let id = session_ref(&self.session).unwrap().id();
            SessionMailbox::notify(id, RESULT.into(), None, true).unwrap();
        }

        async fn send(&self, key: &str, command: Command) {
            let key = CommandKey(key.into());
            let sent = self.host.send(&self.subscription.id, key, command);
            sent.await.unwrap();
        }

        async fn prompt(&self, key: &str) {
            let input = PromptInput {
                text: PROMPT.into(),
                images: Vec::new(),
            };
            self.send(key, Command::Prompt { input }).await;
        }

        /// How the root run ends that ends next.
        async fn run_ended(&mut self) -> RunOutcome {
            loop {
                let told = self.subscription.events.next().await.unwrap();
                self.view.apply(&told);
                if let SessionEvent::RunEnded { outcome, .. } = told.event {
                    return outcome;
                }
            }
        }

        /// Until the next run starts. Whether the host had said that something waits.
        async fn was_told_ahead_of_its_run(&mut self) -> bool {
            let mut was_due = false;
            loop {
                let told = self.subscription.events.next().await.unwrap();
                self.view.apply(&told);
                if matches!(told.event, SessionEvent::RunStarted { .. }) {
                    return was_due;
                }
                was_due = self.view.wakes;
            }
        }

        /// Closes the session, which ran `causes` and told its model the result
        /// once.
        async fn check(mut self, causes: &[RunCause]) {
            self.host.close(self.session.clone()).await.unwrap();
            while let Some(told) = self.subscription.events.next().await {
                self.view.apply(&told);
            }
            let root = &self.view.root;
            let ran: Vec<&RunCause> = root.runs.iter().map(|run| &run.cause).collect();
            assert_eq!(ran, causes.iter().collect::<Vec<_>>());
            let messages = root.transcript.iter().map(|committed| &committed.message);
            let told = messages.filter(|said| said.first_text_content() == Some(RESULT));
            assert_eq!(told.count(), 1, "{ONCE}");
        }
    }

    fn prompted(key: &str) -> RunCause {
        RunCause::Prompt {
            items: vec![QueueItemId(key.into())],
        }
    }

    fn storage(state: &TempDir) -> StateDir {
        StateDir::from_path(state.path().to_path_buf())
    }

    /// Reaches every model but [`UNREACHABLE`] and [`HANGS`].
    struct Connecting(ScriptedProvider);

    impl Connector for Connecting {
        fn connect<'a>(
            &'a self,
            model: &'a mut Model,
            timeouts: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            if model.spec() == UNREACHABLE {
                let message = REFUSED.into();
                return Box::pin(ready(Err(AgentError::Config { message })));
            }
            if model.spec() == HANGS {
                return Box::pin(pending());
            }
            self.0.connect(model, timeouts)
        }
    }

    fn connecting(model: ScriptedProvider, state: &TempDir) -> LocalHost {
        let connector = Connecting(model);
        let stack = ScriptedStack::with_registry(connector, Arc::new(ToolRegistry::new()));
        LocalHost::new(HostParams::new(Arc::new(stack), storage(state)))
    }

    /// The run goes on with the model the session had, and says why.
    #[tokio::test(start_paused = true)]
    async fn a_failed_model_switch_keeps_the_result() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = connecting(ScriptedProvider::new(vec![Turn::Text(REPLY)]), &state);
        let mut client = Client::open(host, cwd.path()).await;
        let change = ConfigChange::Model {
            model: UNREACHABLE.into(),
        };
        client.send(FIRST, Command::Config { change }).await;

        client.notify();

        let outcome = client.run_ended().await;
        assert!(matches!(outcome, RunOutcome::Done { .. }), "{outcome:?}");
        client.check(&[RunCause::Wake]).await;
    }

    /// The run never got to read the result, so it wakes whoever has the session next,
    /// unless the user stopped that run.
    #[test_case(|view| view.wakes, false ; "as_it_goes_out")]
    #[test_case(|view| !view.root.runs.is_empty(), false ; "in_its_run")]
    #[test_case(|view| !view.root.runs.is_empty(), true ; "in_a_run_the_user_stopped")]
    #[tokio::test(start_paused = true)]
    async fn a_session_that_closes_gives_back_the_wake(
        is_there: fn(&SessionView) -> bool,
        is_stopped: bool,
    ) {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = connecting(ScriptedProvider::new(Vec::new()), &state);
        let mut client = Client::open(host, cwd.path()).await;
        let mailbox = SessionMailbox::open(session_ref(&client.session).unwrap().id()).unwrap();
        let change = ConfigChange::Model {
            model: HANGS.into(),
        };
        client.send(FIRST, Command::Config { change }).await;

        client.notify();
        while !is_there(&client.view) {
            let told = client.subscription.events.next().await.unwrap();
            client.view.apply(&told);
        }
        assert!(!mailbox.backlog().wake, "the run claimed it");
        if is_stopped {
            let target = CancelTarget::All;
            client.send(SECOND, Command::Cancel { target }).await;
        }
        client.host.close(client.session.clone()).await.unwrap();

        assert!(mailbox.has_notices());
        assert_eq!(mailbox.backlog().wake, !is_stopped);
    }

    /// The next prompt has the result before it. It wakes nobody again, which
    /// would fail as often as the provider refuses.
    #[tokio::test(start_paused = true)]
    async fn a_refused_wake_is_not_tried_again() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Refuse(REFUSED), Turn::Text(REPLY)]);
        let host = connecting(model, &state);
        let mut client = Client::open(host, cwd.path()).await;

        client.notify();
        let outcome = client.run_ended().await;
        assert!(matches!(outcome, RunOutcome::Error(_)), "{outcome:?}");
        sleep(A_WHILE).await;

        client.prompt(SECOND).await;
        client.run_ended().await;
        client.check(&[RunCause::Wake, prompted(SECOND)]).await;
    }

    /// Its result and the rewind reach the host together. If the run went out
    /// behind the rewind, the agent could not forget the result as it cuts.
    #[tokio::test(start_paused = true)]
    async fn a_rewind_on_its_way_holds_wakes() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let script = vec![Turn::tool(CALL, TOOL, json!({})), Turn::Text(REPLY)];
        let model = ScriptedProvider::new(script);
        let mut client = Client::open(connecting(model.clone(), &state), cwd.path()).await;
        client.prompt(FIRST).await;
        client.run_ended().await;
        let asked = model.requests();
        let mailbox = SessionMailbox::open(session_ref(&client.session).unwrap().id()).unwrap();
        mailbox.track(CALL);

        let notice = BackgroundNotice {
            text: RESULT.into(),
            display: None,
            wake: true,
            end: TaskEnd::Finished,
            markdown: false,
        };
        mailbox.settle(CALL, Some(notice));
        let to = Cursor {
            message: client.view.root.transcript[0].id.clone(),
            side: CursorSide::Before,
        };
        client.send(SECOND, Command::Rewind { to }).await;
        sleep(A_WHILE).await;

        assert_eq!(model.requests(), asked);
        assert!(mailbox.unsettled().is_empty());
        let mut said = Vec::new();
        while let Some(Some(told)) = client.subscription.events.next().now_or_never() {
            if let SessionEvent::Background { wakes, .. } = told.event {
                said.push(wakes);
            }
        }
        assert_eq!(said, [true, false]);
    }

    /// Also for a result no task on the list had.
    #[tokio::test(start_paused = true)]
    async fn a_woken_run_is_told_ahead() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
        let mut client = Client::open(connecting(model, &state), cwd.path()).await;

        client.notify();

        assert!(client.was_told_ahead_of_its_run().await, "{UNSAID}");
        assert!(!client.view.wakes);
        client.run_ended().await;
        client.check(&[RunCause::Wake]).await;
    }

    /// Nothing else happens in the session, as no task of its list ended.
    #[tokio::test(start_paused = true)]
    async fn a_result_under_a_hold_is_told() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
        let mut client = Client::open(connecting(model, &state), cwd.path()).await;
        client.send(FIRST, Command::HoldWakes { on: true }).await;

        client.notify();
        let is_told = timeout(A_TICK, async {
            while !client.view.wakes {
                let told = client.subscription.events.next().await.unwrap();
                client.view.apply(&told);
            }
        });
        assert!(is_told.await.is_ok(), "{UNSAID}");
        assert!(client.view.root.runs.is_empty());

        client.send(SECOND, Command::HoldWakes { on: false }).await;
        client.run_ended().await;
        client.check(&[RunCause::Wake]).await;
    }

    /// The hold only keeps the result from its run until the cancel is there.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_of_all_stops_the_wake_that_is_due() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
        let mut client = Client::open(connecting(model.clone(), &state), cwd.path()).await;
        client.send(FIRST, Command::HoldWakes { on: true }).await;
        client.notify();
        let target = CancelTarget::All;
        client.send(SECOND, Command::Cancel { target }).await;
        client.send(THIRD, Command::HoldWakes { on: false }).await;
        sleep(A_WHILE).await;
        assert_eq!(model.requests(), 0);

        client.prompt(FOURTH).await;
        client.run_ended().await;
        assert!(!client.view.wakes);
        client.check(&[prompted(FOURTH)]).await;
    }

    /// A plugin asks for it as a turn ends, and the turn would be notified as the last.
    #[tokio::test(start_paused = true)]
    async fn a_compaction_a_plugin_asked_for_is_told_ahead() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(Vec::new());
        let mut client = Client::open(connecting(model, &state), cwd.path()).await;
        client.send(FIRST, Command::HoldWakes { on: true }).await;
        let id = session_ref(&client.session).unwrap().id();
        SessionMailbox::request_compact(id, None).unwrap();
        client.send(SECOND, Command::HoldWakes { on: false }).await;

        assert!(client.was_told_ahead_of_its_run().await, "{UNSAID}");
        assert!(!client.view.wakes);
        let started = client.view.root.runs.last().map(|run| &run.cause);
        assert!(
            matches!(started, Some(RunCause::Compact { .. })),
            "{started:?}"
        );
    }

    /// A client that was away for too long is a new one. What it sends again under
    /// the old key still has to hold.
    #[tokio::test(start_paused = true)]
    async fn a_hold_sent_again_is_the_new_clients() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
        let mut client = Client::open(connecting(model.clone(), &state), cwd.path()).await;
        client.send(FIRST, Command::HoldWakes { on: true }).await;
        client.host.detach(&client.subscription.id).await.unwrap();
        client.subscription = Client::subscribe(&client.host, &client.session).await;
        client.send(FIRST, Command::HoldWakes { on: true }).await;

        client.notify();
        sleep(A_WHILE).await;
        assert_eq!(model.requests(), 0);

        client.send(SECOND, Command::HoldWakes { on: false }).await;
        client.run_ended().await;
        client.check(&[RunCause::Wake]).await;
    }
}
