//! The runs nobody sent: one a background result wakes, and the compaction a
//! plugin asked for. The user goes first, so they wait for all the user has
//! under way, and for any client that holds them. Once the input ended they are
//! all that keeps the session up.

use std::future::pending;
use std::time::Duration;

use maki_agent::headless::{SessionInput, batch_key, warn_unreported};
use maki_agent::{
    AgentInput, Backlog, CancelHandle, CompactRequest, CompactTrigger, SessionMailbox,
};
use maki_protocol::{
    Ask, BackgroundMode, EndReason, QueueItemId, RunCause, RunOutcome, SessionEvent,
};
use maki_providers::provider::BoxFuture;
use tokio::time::{Instant, sleep_until};
use tracing::info;

use super::Driver;
use super::clients::source;
use super::queue::Dispatch;
use crate::host::{agent_mode, mint};
use crate::runtime::{JoinKey, SessionRuntime};

const LAPSED_CAUSE: &str = "--background-timeout ran out";
const FAILED_CAUSE: &str = "the last run failed";

/// What a session still waits for once its input ended and ran.
#[derive(Default)]
pub(super) struct LastRuns {
    /// The handlers of the last end, which may ask for more, and then the background work.
    awaited: Option<BoxFuture<'static, ()>>,
    /// When the background work has to be done. One for all of it, so a chain of wakes
    /// cannot keep the process up for good.
    deadline: Option<Instant>,
    /// Whether the last turn failed. Nobody is left to try again then, and a woken one
    /// would most likely fail the same way.
    has_failed: bool,
}

impl LastRuns {
    /// Resolves once [`Driver::end_or_wait`] has to look again. Cancel safe.
    pub(super) async fn due(&mut self) {
        match &mut self.awaited {
            Some(awaited) => awaited.await,
            None => pending().await,
        }
        self.awaited = None;
    }
}

impl Driver {
    /// Whether a result starts a run of an idle session now. A compaction always does.
    pub(super) fn takes_wakes(&self) -> bool {
        let is_in_time = || self.last.deadline.is_some_and(|end| Instant::now() < end);
        match self.background {
            BackgroundMode::Wake => !self.input_ended,
            BackgroundMode::KeepAlive { .. } => !self.last.has_failed && is_in_time(),
            BackgroundMode::Blocking | BackgroundMode::Detached => false,
        }
    }

    /// Whether all the input there will ever be has run.
    fn is_drained(&self) -> bool {
        let is_empty = self.log.view.queue.is_empty() && self.shells.is_idle();
        self.input_ended && is_empty && self.is_idle()
    }

    /// The handlers of the last end come first, as they may ask for another run.
    pub(super) fn end_if_drained(&mut self) {
        if self.is_drained() {
            let told = self.runtime().map(SessionRuntime::dispatched);
            self.last.awaited = told.map(|told| Box::pin(told) as BoxFuture<'static, ()>);
        }
    }

    /// Ends the session, unless a run is left to start or to wait for.
    pub(super) fn end_or_wait(&mut self) {
        if !self.is_drained() {
            return;
        }
        if let Some(awaited) = self.background_work() {
            self.last.awaited = Some(awaited);
        } else if !self.start_compaction(SessionMailbox::take_compact_or_close) {
            self.end_reason.get_or_insert(EndReason::Completed);
            self.begin_finishing();
        }
    }

    /// The work that [`BackgroundMode::KeepAlive`] stays up for. What still runs at the
    /// deadline dies with the process, and the file keeps its receipts.
    fn background_work(&mut self) -> Option<BoxFuture<'static, ()>> {
        let BackgroundMode::KeepAlive { wait_ms } = self.background else {
            return None;
        };
        let mailbox = self.runtime()?.mailbox().clone();
        let until = || Instant::now() + Duration::from_millis(wait_ms);
        let deadline = *self.last.deadline.get_or_insert_with(until);
        if !self.takes_wakes() {
            let cause = match self.last.has_failed {
                true => FAILED_CAUSE,
                false => LAPSED_CAUSE,
            };
            warn_unreported(mailbox.unsettled().len(), cause);
            return None;
        }
        let Backlog { running, wake } = mailbox.backlog();
        (running || wake).then(|| {
            Box::pin(async move {
                tokio::select! {
                    () = sleep_until(deadline) => {}
                    () = mailbox.rests() => {}
                }
            }) as BoxFuture<'static, ()>
        })
    }

    /// Ahead of the word that the root run ends. A compaction is no turn.
    pub(super) fn note_turn_end(&mut self, outcome: &RunOutcome) {
        let run = self.open_root_run();
        if run.is_some_and(|run| !matches!(run.cause, RunCause::Compact { .. })) {
            self.last.has_failed = matches!(outcome, RunOutcome::Error(_));
        }
    }

    /// Where a wake may come from now. `None` while no run may start.
    pub(super) fn waking_mailbox(&self) -> Option<SessionMailbox> {
        let mailbox = self.wake_source()?;
        // A subagent parked on a login keeps nobody else waiting.
        let mut asks = self.log.view.asks.iter();
        let is_waited_for = asks.any(|pending| !matches!(pending.ask, Ask::Auth { .. }));
        // Nobody puts off the end of a session whose input ended.
        let is_put_off = !self.input_ended && (is_waited_for || self.log.wakes_are_held());
        let is_free = self.is_idle() && self.log.view.queue.is_empty() && !is_put_off;
        is_free.then(|| mailbox.clone())
    }

    /// Where something may become due that no client was told of. A form or an ask puts its
    /// run off and not the word of it, or a client that closes the form would take the
    /// session for idle.
    pub(super) fn untold_mailbox(&self) -> Option<SessionMailbox> {
        let is_told = self.log.view.wakes || self.root_running();
        self.wake_source().filter(|_| !is_told).cloned()
    }

    /// `None` once the session starts no run any more.
    fn wake_source(&self) -> Option<&SessionMailbox> {
        let runtime = self.runtime().filter(|_| !self.events_ended)?;
        Some(runtime.mailbox())
    }

    /// Whether a result will start a run by itself, once nothing puts that off, or a
    /// plugin's compaction will. A run on its way may have read it already, and clears what
    /// was said as it starts. So until then nobody takes the session for idle.
    pub(super) fn has_wake(&self) -> bool {
        let is_said = self.log.view.wakes;
        let dispatched = self.hand.dispatched.as_ref();
        dispatched.is_some_and(|dispatch| is_said || dispatch.cause == RunCause::Wake)
            || self
                .wake_source()
                .is_some_and(|mailbox| mailbox.is_due(self.takes_wakes()))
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
        if self.start_compaction(SessionMailbox::take_compact) {
            return;
        }
        // The host never keeps a mode it cannot run. If it did, this must not
        // try again forever.
        let Ok(mode) = agent_mode(&self.mode()) else {
            self.background = BackgroundMode::Detached;
            self.end_if_drained();
            return;
        };
        // What its user types joins the run, as if the user had sent it.
        let mut clients = self.log.clients().iter();
        let user = clients
            .find(|client| client.subscriber.asks.permission)
            .map(|client| client.id.clone());
        let source = source(&self.log, user.as_ref());
        let input =
            AgentInput::from_defaults(String::new(), mode, Vec::new(), self.defaults(), source);
        let key = batch_key(&input).map(|key| (user, key));
        let woken = self
            .hand_from_mailbox(|mailbox| mailbox.claim_wake().then(|| SessionInput::Woken(input)));
        if let Some(cancel) = woken {
            info!(session = %self.session, "a background result starts a run");
            self.started_alone(cancel, RunCause::Wake, key);
        }
    }

    /// `false` when `take` found none, or the session takes nothing any more.
    fn start_compaction(
        &mut self,
        take: impl FnOnce(&SessionMailbox) -> Option<CompactRequest>,
    ) -> bool {
        let workflow = self.defaults().workflow;
        let compaction = self.hand_from_mailbox(|mailbox| {
            let trigger = CompactTrigger::Requested(take(mailbox)?);
            Some(SessionInput::Compaction { trigger, workflow })
        });
        let Some(cancel) = compaction else {
            return false;
        };
        let item = QueueItemId(mint());
        self.started_alone(cancel, RunCause::Compact { item }, None);
        true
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
        if let Some(mailbox) = self.wake_source() {
            mailbox.drop_due(self.takes_wakes());
        }
    }

    fn with_own_mailbox(&self, act: impl FnOnce(&SessionMailbox)) {
        if let Some(runtime) = self.runtime() {
            act(runtime.mailbox());
        }
    }

    /// `None` when `take` finds nothing or the session takes nothing any more.
    fn hand_from_mailbox(
        &self,
        take: impl FnOnce(&SessionMailbox) -> Option<SessionInput>,
    ) -> Option<CancelHandle> {
        let runtime = self.runtime()?;
        let send = || {
            runtime
                .send(take(runtime.mailbox()).ok_or(())?)
                .map_err(drop)
        };
        self.hand.steering.hand_over(Vec::new(), send).ok()
    }

    fn started_alone(&mut self, cancel: CancelHandle, cause: RunCause, joining: Option<JoinKey>) {
        self.hand.joining = joining;
        self.hand.cancel = Some(cancel);
        self.hand.dispatched = Some(Dispatch { cause, by: None });
    }
}

pub(super) async fn due(mailbox: Option<&SessionMailbox>, wakes: bool) {
    match mailbox {
        Some(mailbox) => mailbox.due(wakes).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::path::Path;
    use std::sync::Arc;

    use futures::{FutureExt, StreamExt};
    use maki_agent::headless::Connector;
    use maki_agent::tools::ToolRegistry;
    use maki_agent::{BackgroundNotice, TaskEnd};
    use maki_protocol::{
        AskKinds, CancelTarget, ClientInfo, ClientKind, Command, CommandKey, ConfigChange, Cursor,
        CursorSide, ExcludedTools, Mode, OpenSession, Policy, PromptInput, QuestionMode,
        SessionApi, SessionId, SessionView, StartConfig, SubscribeRequest, Subscriber,
        Subscription,
    };
    use maki_providers::provider::Provider;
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
    const LONG_WAIT: Duration = Duration::from_secs(60 * 60);
    const NEVER_ENDED: &str = "the session stays up although nothing keeps it";
    const GAVE_UP: &str = "the session ended ahead of its background work";
    const KEPT: &str = "a result nobody read is still owed, so the next open tells the model";
    const TOO_LATE: &str = "a request no run can take any more has to fail";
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
            Self::open_with(host, cwd, BackgroundMode::Wake).await
        }

        async fn open_with(host: LocalHost, cwd: &Path, background: BackgroundMode) -> Self {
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

        /// A session whose first turn ran, and left [`CALL`] in the background.
        async fn with_work_out(host: LocalHost, cwd: &Path, background: BackgroundMode) -> Self {
            let mut client = Self::open_with(host, cwd, background).await;
            client.mailbox().track(CALL);
            client.prompt(FIRST).await;
            client.run_ended().await;
            client
        }

        fn mailbox(&self) -> SessionMailbox {
            SessionMailbox::open(session_ref(&self.session).unwrap().id()).unwrap()
        }

        async fn heard_all(&mut self) {
            while let Some(told) = self.subscription.events.next().await {
                self.view.apply(&told);
            }
        }

        /// What ran once the session ended by itself.
        async fn ended(&mut self) -> Vec<RunCause> {
            let over = timeout(LONG_WAIT, self.heard_all()).await;
            over.expect(NEVER_ENDED);
            let runs = self.view.root.runs.iter();
            runs.map(|run| run.cause.clone()).collect()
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

    fn keep_alive(wait: Duration) -> BackgroundMode {
        let wait_ms = u64::try_from(wait.as_millis()).unwrap();
        BackgroundMode::KeepAlive { wait_ms }
    }

    fn settle(mailbox: &SessionMailbox) {
        let notice = BackgroundNotice {
            text: RESULT.into(),
            display: None,
            wake: true,
            end: TaskEnd::Finished,
            markdown: false,
        };
        mailbox.settle(CALL, Some(notice));
    }

    /// While input may come, a result waits for the next prompt. After that no hold puts its
    /// run off, as the session would end without it.
    #[test_case(true ; "one_that_was_there_before")]
    #[test_case(false ; "one_that_comes_after")]
    #[tokio::test(start_paused = true)]
    async fn a_result_wakes_a_run_once_the_input_ended(is_early: bool) {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Text(REPLY), Turn::Text(REPLY)]);
        let host = connecting(model.clone(), &state);
        let mut client = Client::with_work_out(host, cwd.path(), keep_alive(LONG_WAIT)).await;
        client.send(FOURTH, Command::HoldWakes { on: true }).await;
        let mailbox = client.mailbox();
        if is_early {
            settle(&mailbox);
            sleep(A_WHILE).await;
            assert_eq!(model.requests(), 1);
        }

        client.send(SECOND, Command::EndInput).await;
        if !is_early {
            assert!(
                timeout(A_WHILE, client.heard_all()).await.is_err(),
                "{GAVE_UP}"
            );
            settle(&mailbox);
        }

        assert_eq!(client.ended().await, [prompted(FIRST), RunCause::Wake]);
        assert!(mailbox.unsettled().is_empty());
    }

    /// A wake that came in during the last turn must not outrun the deadline, or a chain of
    /// them would keep the process up.
    #[test_case(A_WHILE, false ; "while_work_is_still_out")]
    #[test_case(Duration::ZERO, true ; "over_a_queued_wake")]
    #[tokio::test(start_paused = true)]
    async fn the_wait_for_background_work_has_an_end(wait: Duration, is_settled: bool) {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
        let host = connecting(model, &state);
        let mut client = Client::with_work_out(host, cwd.path(), keep_alive(wait)).await;
        let mailbox = client.mailbox();
        if is_settled {
            settle(&mailbox);
        }

        client.send(SECOND, Command::EndInput).await;
        if !is_settled {
            let early = timeout(wait / 2, client.heard_all()).await;
            assert!(early.is_err(), "{GAVE_UP}");
        }

        assert_eq!(client.ended().await, [prompted(FIRST)]);
        assert_eq!(mailbox.unsettled(), [CALL], "{KEPT}");
    }

    /// Nobody is left to try again, and a woken turn would most likely fail the same way.
    #[tokio::test(start_paused = true)]
    async fn a_failed_turn_is_the_last_one_once_the_input_ended() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Refuse(REFUSED)]);
        let host = connecting(model, &state);
        let mut client = Client::with_work_out(host, cwd.path(), keep_alive(LONG_WAIT)).await;
        let mailbox = client.mailbox();
        settle(&mailbox);

        client.send(SECOND, Command::EndInput).await;

        assert_eq!(client.ended().await, [prompted(FIRST)]);
        assert_eq!(mailbox.unsettled(), [CALL], "{KEPT}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_compaction_leaves_the_results_their_run() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let script = vec![Turn::Text(REPLY), Turn::Refuse(REFUSED), Turn::Text(REPLY)];
        let host = connecting(ScriptedProvider::new(script), &state);
        let mut client = Client::with_work_out(host, cwd.path(), keep_alive(LONG_WAIT)).await;
        let instructions = None;
        client.send(SECOND, Command::Compact { instructions }).await;
        let outcome = client.run_ended().await;
        assert!(matches!(outcome, RunOutcome::Error(_)), "{outcome:?}");
        settle(&client.mailbox());

        client.send(THIRD, Command::EndInput).await;

        assert_eq!(client.ended().await.last(), Some(&RunCause::Wake));
    }

    /// The switch came after the last prompt.
    #[tokio::test(start_paused = true)]
    async fn a_run_after_the_input_goes_by_the_mode_of_then() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let model = ScriptedProvider::new(vec![Turn::Text(REPLY), Turn::Text(REPLY)]);
        let host = connecting(model, &state);
        let mut client = Client::with_work_out(host, cwd.path(), keep_alive(LONG_WAIT)).await;
        let mode = Mode::Plan { path: None };
        let change = ConfigChange::Mode { mode };
        client.send(SECOND, Command::Config { change }).await;
        settle(&client.mailbox());

        client.send(THIRD, Command::EndInput).await;

        assert_eq!(client.ended().await, [prompted(FIRST), RunCause::Wake]);
        let mut told = client.view.root.transcript.iter();
        assert!(told.any(|committed| committed.message.is_context_update()));
    }

    /// As an editor has it: the results ride the next prompt, and none comes.
    #[tokio::test(start_paused = true)]
    async fn a_detached_session_ends_with_its_input() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = connecting(ScriptedProvider::new(vec![Turn::Text(REPLY)]), &state);
        let mut client = Client::with_work_out(host, cwd.path(), BackgroundMode::Detached).await;

        client.send(SECOND, Command::EndInput).await;

        assert_eq!(client.ended().await, [prompted(FIRST)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_close_ends_the_wait_for_background_work() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = connecting(ScriptedProvider::new(vec![Turn::Text(REPLY)]), &state);
        let mut client = Client::with_work_out(host, cwd.path(), keep_alive(LONG_WAIT)).await;
        let mailbox = client.mailbox();
        client.send(SECOND, Command::EndInput).await;

        client.host.close(client.session.clone()).await.unwrap();

        assert_eq!(client.ended().await, [prompted(FIRST)]);
        assert_eq!(mailbox.unsettled(), [CALL], "{KEPT}");
    }

    /// Under every frontend, and also as the last run of a session.
    #[test_case(BackgroundMode::Blocking, false ; "print")]
    #[test_case(BackgroundMode::Detached, false ; "acp")]
    #[test_case(BackgroundMode::Detached, true ; "as_the_input_ends")]
    #[tokio::test(start_paused = true)]
    async fn what_a_plugin_compacts_waits_for_no_prompt(
        background: BackgroundMode,
        has_ended: bool,
    ) {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = connecting(ScriptedProvider::new(Vec::new()), &state);
        let mut client = Client::open_with(host, cwd.path(), background).await;
        let mailbox = client.mailbox();
        SessionMailbox::request_compact(mailbox.session_id(), None).unwrap();
        if !has_ended {
            client.run_ended().await;
        }
        client.send(FIRST, Command::EndInput).await;

        let causes = client.ended().await;
        assert!(
            matches!(causes[..], [RunCause::Compact { .. }]),
            "{causes:?}"
        );
        let late = SessionMailbox::request_compact(mailbox.session_id(), None);
        assert!(late.is_err(), "{TOO_LATE}");
    }
}
