//! Calls that clients move to the background, each from its command to its ack.
//! Its plugin decides in its own time, and the receipt is told after that. So the
//! ack comes later than those of other commands, and the session goes on
//! meanwhile.

use std::future::{Future, poll_fn};
use std::mem;
use std::task::{Context, Poll, Waker};

use futures::FutureExt;
use maki_lua::MoveOutcome;
use maki_protocol::{
    ApiError, Ask, CommandAck, CommandKey, RejectCode, SessionId, SessionView, SubscriptionId,
    ThreadView, ToolCallId,
};
use tokio::sync::oneshot;

use super::acks::{Acks, key_reused};
use super::rejected;
use crate::projection::is_open;

const NOT_IN_THE_FOREGROUND: &str = "no call runs in the foreground under this id";
const AWAITS_PERMISSION: &str = "the call waits for a permission answer";
const NOT_FOR_THE_BACKGROUND: &str = "the call cannot run in the background";
const ENDED_FIRST: &str = "the call ended before it moved";

type Reply = oneshot::Sender<Result<CommandAck, ApiError>>;

/// The moves without an ack, oldest first.
#[derive(Default)]
pub(super) struct Moves(Vec<Move>);

struct Move {
    key: CommandKey,
    /// Of its command, see [`super::acks::digest`].
    digest: u64,
    by: SubscriptionId,
    call: ToolCallId,
    /// The subagent that made the call, `None` for the root. An old session can
    /// hold one id in several threads.
    child: Option<SessionId>,
    state: State,
    /// More than one once the command was sent again.
    replies: Vec<Reply>,
}

enum State {
    Asked(oneshot::Receiver<MoveOutcome>),
    Refused(String),
    /// The plugin moved it. The receipt still has to reach the log.
    Moved,
}

impl Moves {
    /// `Some` for a key that waits here already. Its command moves nothing
    /// again and gets the ack of the first, while any other is refused.
    pub(super) fn resend(&self, key: &CommandKey, digest: u64) -> Option<Result<(), ApiError>> {
        let waiting = self.0.iter().find(|asked| asked.key == *key)?;
        Some(match waiting.digest == digest {
            true => Ok(()),
            false => Err(key_reused()),
        })
    }

    /// `ask` puts it to the plugin, unless the fold rules the move out.
    pub(super) fn start(
        &mut self,
        view: &SessionView,
        (key, digest): (CommandKey, u64),
        by: SubscriptionId,
        call: ToolCallId,
        ask: impl FnOnce(&ToolCallId) -> oneshot::Receiver<MoveOutcome>,
    ) -> Result<(), ApiError> {
        let child = made_in(view, &call).ok_or_else(|| not_movable(NOT_IN_THE_FOREGROUND))?;
        if awaits_permission(view, child.as_ref(), &call) {
            return Err(not_movable(AWAITS_PERMISSION));
        }
        self.0.push(Move {
            state: State::Asked(ask(&call)),
            key,
            digest,
            by,
            call,
            child,
            replies: Vec::new(),
        });
        Ok(())
    }

    /// Answers `reply` with the ack of `key`, once there is one.
    pub(super) fn wait(&mut self, key: &CommandKey, reply: Reply) {
        if let Some(waiting) = self.0.iter_mut().find(|asked| asked.key == *key) {
            waiting.replies.push(reply);
        }
    }

    /// Resolves once a plugin answered.
    pub(super) fn answered(&mut self) -> impl Future<Output = ()> {
        poll_fn(|cx| {
            let mut heard = false;
            for asked in &mut self.0 {
                heard |= asked.hear(cx);
            }
            match heard {
                true => Poll::Ready(()),
                false => Poll::Pending,
            }
        })
    }

    /// Who moved `call`, as its receipt comes in. That can beat the answer of
    /// the plugin, so whoever waits for the call counts too. The plugin answers
    /// in order, so the refusal of an earlier mover is here already.
    pub(super) fn sender(&mut self, call: &str) -> Option<SubscriptionId> {
        let mut unwoken = Context::from_waker(Waker::noop());
        let mut movers = self.0.iter_mut().filter(|asked| asked.call.0 == call);
        movers.find_map(|mover| {
            mover.hear(&mut unwoken);
            let is_refused = matches!(mover.state, State::Refused(_));
            (!is_refused).then(|| mover.by.clone())
        })
    }

    /// Acks each move `view` shows as done, so the ack follows the events
    /// (decision 15), and each that will not happen.
    pub(super) fn settle(&mut self, view: &SessionView, acks: &mut Acks) {
        for asked in mem::take(&mut self.0) {
            let Some(acked) = asked.acked(view) else {
                self.0.push(asked);
                continue;
            };
            if let Ok(ack) = &acked {
                acks.keep(asked.key, asked.digest, ack.clone());
            }
            for reply in asked.replies {
                let _ = reply.send(acked.clone());
            }
        }
    }
}

impl Move {
    fn hear(&mut self, cx: &mut Context<'_>) -> bool {
        let State::Asked(answer) = &mut self.state else {
            return false;
        };
        let Poll::Ready(outcome) = answer.poll_unpin(cx) else {
            return false;
        };
        self.state = match outcome {
            Ok(MoveOutcome::Moved) => State::Moved,
            Ok(MoveOutcome::NotMovable(reason)) => State::Refused(reason),
            // No answer means that the plugin host is gone.
            Ok(MoveOutcome::NoHook) | Err(_) => State::Refused(NOT_FOR_THE_BACKGROUND.into()),
        };
        true
    }

    fn acked(&self, view: &SessionView) -> Option<Result<CommandAck, ApiError>> {
        match &self.state {
            State::Asked(_) => None,
            State::Refused(reason) => Some(Err(not_movable(reason))),
            State::Moved => {
                let thread = match &self.child {
                    None => Some(&view.root),
                    Some(child) => view.children.get(child),
                };
                let state = thread.and_then(|thread| thread.calls.get(&self.call));
                match state.map(|state| &state.call) {
                    Some(call) if call.moved_at.is_some() => Some(Ok(CommandAck::Accepted)),
                    Some(call) if is_open(call) => None,
                    // An output layer denied the receipt, or its run was cut.
                    _ => Some(Err(not_movable(ENDED_FIRST))),
                }
            }
        }
    }
}

/// The thread where `call` runs in the foreground: `Some(None)` for the root.
fn made_in(view: &SessionView, call: &ToolCallId) -> Option<Option<SessionId>> {
    let runs_it = |thread: &ThreadView| {
        let state = thread.calls.get(call);
        state.is_some_and(|state| is_open(&state.call) && state.call.moved_at.is_none())
    };
    if runs_it(&view.root) {
        return Some(None);
    }
    let mut children = view.children.iter();
    let (child, _) = children.find(|(_, thread)| runs_it(thread))?;
    Some(Some(child.clone()))
}

fn awaits_permission(view: &SessionView, child: Option<&SessionId>, call: &ToolCallId) -> bool {
    view.asks.iter().any(|pending| {
        matches!(&pending.ask, Ask::Permission(asked) if asked.tool_call == *call)
            && pending.origin.as_ref().map(|origin| &origin.child) == child
    })
}

fn not_movable(reason: &str) -> ApiError {
    rejected(RejectCode::NotMovable, reason)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use futures::FutureExt;
    use futures::future::{join, join3};
    use maki_agent::tools::ToolRegistry;
    use maki_lua::agent_autocmd::HostEvent;
    use maki_lua::{EventHandle, Interaction, PluginHost};
    use maki_protocol::{
        AskAnswer, AskKinds, Attendance, BackgroundMode, CancelTarget, ClientInfo, ClientKind,
        Command, ExcludedTools, LiveState, OpenSession, PermissionAnswer, Policy, PromptInput,
        QuestionMode, Sequenced, SessionApi, SessionEvent, StartConfig, SubagentStatus, Subscriber,
        ToolCall, ToolStatus, feature,
    };
    use maki_storage::StateDir;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::timeout;

    use super::super::acks::digest;
    use super::*;
    use crate::host::{HostParams, LocalHost, ended, session_ref};
    use crate::lua::LuaHost;
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch};

    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const THIRD: &str = "k-3";
    const FOURTH: &str = "k-4";
    const FIFTH: &str = "k-5";
    const CLIENT: &str = "moves-tests";
    const REPLY: &str = "done";
    const PLUGIN: &str = "jobs";
    const JOB: &str = "job";
    const GUARDED: &str = "guarded";
    const JOB_CALL: &str = "toolu_job";
    const DELEGATE: &str = "delegate";
    const DELEGATE_CALL: &str = "toolu_delegate";
    const BESIDE: &str = "beside";
    const BESIDE_CALL: &str = "toolu_beside";
    const HEARD: &str = "heard";
    const HEARD_CALL: &str = "toolu_heard";
    const UNKNOWN_CALL: &str = "toolu_never_made";
    const DECLINED: &str = "busy with an edit";
    const HOOK_RAN_ONCE: &str = "moved 1 times";
    const HANG_GUARD: Duration = Duration::from_secs(60);
    /// Longer than any test runs.
    const KEEP_ALIVE_MS: u64 = 10 * 60 * 1000;
    const HUNG: &str = "the test hung: what it waited for never came";
    const HELD_UP: &str = "a command waited for the hook of a move";
    const ENDED_WITH_WORK: &str = "the host would end the work in the background";
    const NEVER_IDLE: &str = "the host would stay for good";
    const MOVED_TWICE: &str = "a call moves once";
    const ACK_FIRST: &str = "the ack beat the events";
    const WOKEN: &str = "a stop of the user wakes no run";

    /// `job` and `guarded` wait until they are stopped, and `heard` says which stops
    /// the plugin was told of. A hook that hangs answers at the next of those.
    const JOBS: &str = r#"
-- Held, or the GC takes the callback and fails the wait.
local parked = {}
local function park()
  maki.async.await(1, function(done)
    table.insert(parked, done)
  end)
end
local stopped = {}
maki.api.create_autocmd("TaskStopped", {
  callback = function(ev)
    table.insert(stopped, ev.data.id .. " of " .. tostring(ev.data.plugin))
    for _, done in ipairs(parked) do
      done()
    end
  end,
})
local moves = 0
local function work(input, ctx)
  local wake
  local is_stopped = false
  maki.async.on_cancel(function()
    ctx:finish({ llm_output = "stopped" })
    is_stopped = true
    if wake then
      wake()
    end
  end)
  if input.hook ~= "none" then
    ctx:on_background(function()
      if input.hook == "declines" then
        return nil, "busy with an edit"
      end
      if input.hook == "hangs" then
        ctx:set_movable(false)
        park()
      end
      moves = moves + 1
      return "moved " .. moves .. " times"
    end)
  end
  -- A test can stop the call as soon as it can move.
  if not is_stopped then
    maki.async.await(1, function(done)
      wake = done
    end)
  end
end
maki.api.register_tool({
  name = "job",
  description = "waits to be stopped",
  schema = { type = "object", properties = { hook = { type = "string" } } },
  handler = work,
})
maki.api.register_tool({
  name = "guarded",
  description = "asks first",
  schema = { type = "object", properties = { target = { type = "string" } } },
  permission = "run",
  permission_scopes = "target",
  handler = work,
})
maki.api.register_tool({
  name = "heard",
  description = "says which tasks the user stopped",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function()
    return table.concat(stopped, ", ")
  end,
})
maki.api.register_tool({
  name = "delegate",
  description = "asks a subagent",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local sess = assert(maki.agent.session(ctx, {
      name = "sub",
      audience = "general_sub",
      tools = { { name = "job", description = "waits", input_schema = { type = "object" } } },
    }))
    local reply, err = sess:prompt("look around")
    sess:close()
    return { llm_output = err or reply.text, is_error = err ~= nil }
  end,
})
maki.api.register_tool({
  name = "beside",
  description = "starts a session of the plugin's own",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local sess = assert(maki.agent.session({
      session = ctx:session_id(),
      name = "own",
      scope = "session",
    }))
    maki.async.spawn(function()
      sess:prompt("look around")
      sess:close()
    end)
    return "started"
  end,
})
"#;

    struct Rig {
        host: LocalHost,
        plugins: PluginHost,
        session: SessionId,
        _cwd: TempDir,
        _state: TempDir,
    }

    impl Rig {
        async fn new(turns: Vec<Turn>, background: BackgroundMode) -> (Self, Watch) {
            let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            // A subagent runs the tools of the process's own registry.
            let registry = Arc::clone(ToolRegistry::global_arc());
            let plugins =
                PluginHost::start(Arc::clone(&registry), Interaction::None, true).unwrap();
            plugins.load_source(PLUGIN, JOBS).unwrap();
            let stack = ScriptedStack::with_registry(ScriptedProvider::new(turns), registry);
            let storage = StateDir::from_path(state.path().to_path_buf());
            let host = LocalHost::new(HostParams {
                lua: Some(LuaHost::shared(plugins.event_handle())),
                ..HostParams::new(Arc::new(stack), storage)
            });
            let open = OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
                policy: Policy {
                    background,
                    questions: QuestionMode::Excluded,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = host.open(open).await.unwrap().id;
            let rig = Self {
                host,
                plugins,
                session,
                _cwd: cwd,
                _state: state,
            };
            let watch = rig.watch().await;
            rig.send(&watch, FIRST, prompt()).await.unwrap();
            (rig, watch)
        }

        async fn watch(&self) -> Watch {
            let subscriber = Subscriber {
                attendance: Attendance::Interactive,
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
            Watch::attach(&self.host, &self.session, subscriber).await
        }

        fn plugins(&self) -> EventHandle {
            self.plugins.event_handle()
        }

        async fn send(
            &self,
            watch: &Watch,
            key: &str,
            command: Command,
        ) -> Result<CommandAck, ApiError> {
            let sent = self.host.send(&watch.id, CommandKey(key.into()), command);
            timeout(HANG_GUARD, sent).await.expect(HUNG)
        }

        /// Which stops the plugin was told of. How many turns a stopped job costs is
        /// a matter of time, so texts can be left before the call that asks.
        async fn heard(&self, watch: &mut Watch) -> String {
            let told = |event: &Sequenced| match &event.event {
                SessionEvent::ToolCall { call } if call.id.0 == HEARD_CALL => {
                    Some(Some(call.output.as_ref()?.text.clone()))
                }
                SessionEvent::RunEnded { .. } if event.origin.is_none() => Some(None),
                _ => None,
            };
            let last = watch.view.root.runs.last();
            if last.is_none_or(|run| run.ended.is_none()) {
                timeout(HANG_GUARD, watch.run_ended()).await.expect(HUNG);
            }
            for key in [HEARD, HEARD_CALL] {
                self.send(watch, key, prompt()).await.unwrap();
                if let Some(heard) = find(watch, told).await {
                    return heard;
                }
            }
            panic!("{HUNG}: {:#?}", watch.seen)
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

    fn move_call(call: &str) -> Command {
        Command::Background {
            call: ToolCallId(call.into()),
        }
    }

    fn stop_task(call: &str) -> Command {
        Command::TaskStop {
            call: ToolCallId(call.into()),
        }
    }

    fn draft() -> Command {
        Command::SetDraft {
            text: REPLY.into(),
            writers: None,
        }
    }

    fn job(hook: &str) -> Turn {
        Turn::tool(JOB_CALL, JOB, json!({ "hook": hook }))
    }

    /// A job of the root, or of a subagent it asked.
    fn job_of(by_subagent: bool) -> Vec<Turn> {
        let delegate = Turn::tool(DELEGATE_CALL, DELEGATE, json!({}));
        let mut turns = Vec::from_iter(by_subagent.then_some(delegate));
        turns.extend([job(""), Turn::Text(REPLY), Turn::Text(REPLY)]);
        turns
    }

    async fn find<T>(watch: &mut Watch, pick: impl Fn(&Sequenced) -> Option<T>) -> T {
        let found = timeout(HANG_GUARD, watch.find(pick)).await;
        found.unwrap_or_else(|_| panic!("{HUNG}: {:#?}", watch.seen))
    }

    async fn movable(watch: &mut Watch) {
        told_movable(watch, true).await;
    }

    async fn told_movable(watch: &mut Watch, expected: bool) {
        let is_told = |event: &Sequenced| match &event.event {
            SessionEvent::ToolMovable { call, movable } if call.0 == JOB_CALL => {
                (*movable == expected).then_some(())
            }
            _ => None,
        };
        find(watch, is_told).await;
    }

    async fn upsert(watch: &mut Watch, call: &str, is_it: fn(&ToolCall) -> bool) -> ToolCall {
        let picked = |event: &Sequenced| match &event.event {
            SessionEvent::ToolCall { call: told } if told.id.0 == call && is_it(told) => {
                Some(told.clone())
            }
            _ => None,
        };
        find(watch, picked).await
    }

    async fn running(watch: &mut Watch, call: &str) {
        upsert(watch, call, |call| call.status == ToolStatus::Running).await;
    }

    /// Each move of the job on the log, with its receipt.
    fn moves(told: &[Sequenced]) -> Vec<(&Sequenced, &str)> {
        told.iter()
            .filter_map(|event| match &event.event {
                SessionEvent::ToolCall { call } if call.id.0 == JOB_CALL && call.backgrounded => {
                    Some((event, &*call.output.as_ref()?.text))
                }
                _ => None,
            })
            .collect()
    }

    fn refused_with(code: RejectCode, acked: &Result<CommandAck, ApiError>) -> bool {
        matches!(acked, Err(ApiError::Rejected { code: refused, .. }) if *refused == code)
    }

    #[test_case(false ; "of_the_root")]
    #[test_case(true ; "of_a_subagent")]
    #[tokio::test]
    async fn a_call_moves_once_and_its_ack_follows(by_subagent: bool) {
        let (rig, mut watch) = Rig::new(job_of(by_subagent), BackgroundMode::Detached).await;
        movable(&mut watch).await;

        let moved = join(
            rig.send(&watch, SECOND, move_call(JOB_CALL)),
            rig.send(&watch, SECOND, move_call(JOB_CALL)),
        );
        assert_eq!(
            moved.await,
            (Ok(CommandAck::Accepted), Ok(CommandAck::Accepted))
        );
        let mover = watch.id.clone();
        let told = moves(watch.ready());
        let [(event, receipt)] = told[..] else {
            panic!("{ACK_FIRST}: {told:?}");
        };
        assert_eq!(event.by, Some(mover));
        assert_eq!(event.origin.is_some(), by_subagent);
        assert!(receipt.starts_with(HOOK_RAN_ONCE), "{receipt}");

        let resent = rig.send(&watch, SECOND, move_call(JOB_CALL)).await;
        assert_eq!(resent, Ok(CommandAck::Accepted));
        let again = rig.send(&watch, THIRD, move_call(JOB_CALL)).await;
        assert!(refused_with(RejectCode::NotMovable, &again), "{again:?}");
        assert!(moves(watch.ready()).is_empty(), "{MOVED_TWICE}");
    }

    /// A dev server goes on when its run is over. One that a subagent of the run started
    /// ends with it.
    #[tokio::test]
    async fn a_job_in_the_background_keeps_the_host_up() {
        let (rig, mut watch) = Rig::new(job_of(false), BackgroundMode::Detached).await;
        movable(&mut watch).await;
        rig.send(&watch, SECOND, move_call(JOB_CALL)).await.unwrap();
        find(&mut watch, |told| {
            matches!(told.event, SessionEvent::RunEnded { .. }).then_some(())
        })
        .await;
        assert_eq!(watch.view.state(), LiveState::Idle);
        assert!(rig.host.is_busy().await, "{ENDED_WITH_WORK}");

        rig.send(&watch, THIRD, stop_task(JOB_CALL)).await.unwrap();
        upsert(&mut watch, JOB_CALL, |call| !call.backgrounded).await;
        assert!(!rig.host.is_busy().await, "{NEVER_IDLE}");
    }

    /// Ctrl+B in the process of the host, and a second client.
    #[tokio::test]
    async fn one_of_many_movers_moves_the_call() {
        let (rig, mut watch) = Rig::new(job_of(false), BackgroundMode::Detached).await;
        let mut other = rig.watch().await;
        movable(&mut watch).await;

        let chat = session_ref(&rig.session).unwrap().id();
        let pressed = rig.plugins().request_background_in(chat, JOB_CALL.into());
        let (pressed, first, second) = join3(
            pressed,
            rig.send(&watch, SECOND, move_call(JOB_CALL)),
            rig.send(&other, THIRD, move_call(JOB_CALL)),
        )
        .await;

        let won = usize::from(pressed == Ok(MoveOutcome::Moved))
            + usize::from(first.is_ok())
            + usize::from(second.is_ok());
        assert_eq!(won, 1, "{MOVED_TWICE}");
        for lost in [first, second].iter().filter(|acked| acked.is_err()) {
            assert!(refused_with(RejectCode::NotMovable, lost), "{lost:?}");
        }
        upsert(&mut other, JOB_CALL, |call| call.backgrounded).await;
        other.ready();
        let told = moves(&other.seen);
        assert_eq!(told.len(), 1, "{MOVED_TWICE}");
        assert!(told[0].1.starts_with(HOOK_RAN_ONCE), "{}", told[0].1);
    }

    #[test_case("declines", JOB_CALL, DECLINED ; "one_that_declines")]
    #[test_case("none", JOB_CALL, NOT_FOR_THE_BACKGROUND ; "one_without_a_hook")]
    #[test_case("", UNKNOWN_CALL, NOT_IN_THE_FOREGROUND ; "one_never_made")]
    #[tokio::test]
    async fn any_other_call_is_refused_and_says_why(hook: &str, call: &str, why: &str) {
        let turns = vec![job(hook), Turn::Text(REPLY)];
        let (rig, mut watch) = Rig::new(turns, BackgroundMode::Detached).await;
        running(&mut watch, JOB_CALL).await;
        if hook != "none" {
            movable(&mut watch).await;
        }
        let refused = rig.send(&watch, SECOND, move_call(call)).await;
        assert_eq!(refused, Err(not_movable(why)));
    }

    #[tokio::test]
    async fn a_call_that_waits_for_a_permission_stays() {
        let turns = vec![
            Turn::tool(JOB_CALL, GUARDED, json!({ "target": JOB })),
            Turn::Text(REPLY),
        ];
        let (rig, mut watch) = Rig::new(turns, BackgroundMode::Detached).await;
        let asked = |event: &Sequenced| match &event.event {
            SessionEvent::Ask { id, .. } => Some(id.clone()),
            _ => None,
        };
        let ask = find(&mut watch, asked).await;
        let refused = rig.send(&watch, SECOND, move_call(JOB_CALL)).await;
        assert_eq!(refused, Err(not_movable(AWAITS_PERMISSION)));

        let answer = AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        };
        let answer = Command::Answer { ask, answer };
        rig.send(&watch, THIRD, answer).await.unwrap();
        movable(&mut watch).await;
        let moved = rig.send(&watch, SECOND, move_call(JOB_CALL)).await;
        assert_eq!(moved, Ok(CommandAck::Accepted));
    }

    /// Esc after Ctrl+B has to land, whatever the plugin does meanwhile.
    #[test_case(false ; "until_it_answers")]
    #[test_case(true ; "until_the_session_closes")]
    #[tokio::test]
    async fn a_hook_that_hangs_holds_up_only_its_move(closes: bool) {
        let turns = vec![job("hangs"), Turn::Text(REPLY)];
        let (rig, mut watch) = Rig::new(turns, BackgroundMode::Detached).await;
        movable(&mut watch).await;
        let mover = rig.watch().await;
        let mut waiting = Box::pin(rig.send(&mover, SECOND, move_call(JOB_CALL)));
        assert!(waiting.as_mut().now_or_never().is_none());
        // The hook says so as it starts to hang.
        told_movable(&mut watch, false).await;

        let reused = rig.send(&mover, SECOND, draft()).await;
        assert_eq!(reused, Err(key_reused()));
        let drafted = rig.send(&mover, THIRD, draft()).await;
        assert_eq!(drafted, Ok(CommandAck::Accepted));
        let target = CancelTarget::All;
        let cut = rig.send(&mover, FOURTH, Command::Cancel { target }).await;
        assert_eq!(cut, Ok(CommandAck::Accepted));
        assert!(waiting.as_mut().now_or_never().is_none(), "{HELD_UP}");

        if closes {
            let closed = rig.host.close(rig.session.clone());
            timeout(HANG_GUARD, closed).await.expect(HUNG).unwrap();
        } else {
            let release = HostEvent::TaskStopped {
                id: JOB_CALL,
                plugin: None,
            };
            rig.plugins().fire(Some(&rig.session), release);
        }
        let refused = waiting.await;
        // A session can be gone before the plugin says no.
        let is_gone = closes && refused == Err(ended(&rig.session));
        assert!(
            is_gone || refused_with(RejectCode::NotMovable, &refused),
            "{refused:?}"
        );
        timeout(HANG_GUARD, watch.run_ended()).await.expect(HUNG);
        assert!(moves(&watch.seen).is_empty());
    }

    /// The plugin's word can come before the receipt, which an output layer may
    /// still deny.
    #[test_case(|call| call.moved_at = Some(1), Some(true) ; "acked_once_the_log_has_it")]
    #[test_case(|_| {}, None ; "waits_for_the_receipt")]
    #[test_case(|call| call.status = ToolStatus::Error, Some(false) ; "refused_when_the_call_ended")]
    #[tokio::test]
    async fn the_plugins_word_waits_for_the_receipt(
        then: fn(&mut ToolCall),
        expected: Option<bool>,
    ) {
        let (rig, mut watch) = Rig::new(job_of(false), BackgroundMode::Detached).await;
        movable(&mut watch).await;
        let mut view = watch.view.clone();
        let (mut moves, mut acks) = (Moves::default(), Acks::default());
        let (key, call) = (CommandKey(SECOND.into()), ToolCallId(JOB_CALL.into()));
        let digest = digest(&move_call(JOB_CALL));
        let (outcome, answer) = oneshot::channel();
        let by = watch.id.clone();
        moves
            .start(&view, (key.clone(), digest), by, call.clone(), |_| answer)
            .unwrap();
        let (reply, mut acked) = oneshot::channel();
        moves.wait(&key, reply);

        outcome.send(MoveOutcome::Moved).unwrap();
        moves.answered().await;
        then(&mut view.root.calls.get_mut(&call).unwrap().call);
        moves.settle(&view, &mut acks);

        assert_eq!(acked.try_recv().ok().map(|acked| acked.is_ok()), expected);
        let is_kept = acks.resend(&key, digest).is_some();
        assert_eq!(is_kept, expected == Some(true));
        drop(rig);
    }

    /// The refusal of one mover and the receipt of the next can wait for the
    /// driver together.
    #[tokio::test]
    async fn a_receipt_is_of_no_mover_the_plugin_refused() {
        let (_rig, mut watch) = Rig::new(job_of(false), BackgroundMode::Detached).await;
        movable(&mut watch).await;
        let mut moves = Moves::default();
        let [declined, _moving] = [FIRST, SECOND].map(|mover| {
            let (outcome, answer) = oneshot::channel();
            let sent = (CommandKey(mover.into()), digest(&move_call(JOB_CALL)));
            let (by, call) = (SubscriptionId(mover.into()), ToolCallId(JOB_CALL.into()));
            moves
                .start(&watch.view, sent, by, call, |_| answer)
                .unwrap();
            outcome
        });
        declined
            .send(MoveOutcome::NotMovable(DECLINED.into()))
            .unwrap();
        let mover = SubscriptionId(SECOND.into());
        assert_eq!(moves.sender(JOB_CALL), Some(mover));
    }

    /// A moved call of a subagent too, which no `CancelTarget` names.
    #[test_case(false ; "of_the_root")]
    #[test_case(true ; "of_a_subagent")]
    #[tokio::test]
    async fn a_moved_call_is_stopped_once_and_the_plugins_hear_of_it(by_subagent: bool) {
        let mut turns = job_of(by_subagent);
        if by_subagent {
            // The subagent answers its moved call, then the chat its subagent.
            turns.push(Turn::Text(REPLY));
        }
        turns.push(Turn::tool(HEARD_CALL, HEARD, json!({})));
        turns.push(Turn::Text(REPLY));
        if !by_subagent {
            // The root answers its receipt alone.
            turns.remove(2);
        }
        let (rig, mut watch) = Rig::new(turns, BackgroundMode::Detached).await;
        movable(&mut watch).await;
        let in_front = rig.send(&watch, SECOND, stop_task(JOB_CALL)).await;
        assert!(
            refused_with(RejectCode::NotRunning, &in_front),
            "{in_front:?}"
        );
        rig.send(&watch, THIRD, move_call(JOB_CALL)).await.unwrap();

        let stopped = rig.send(&watch, FOURTH, stop_task(JOB_CALL)).await;
        assert_eq!(stopped, Ok(CommandAck::Accepted));
        let end = upsert(&mut watch, JOB_CALL, |call| call.ended_at.is_some()).await;
        assert_eq!(end.status, ToolStatus::Cancelled);
        let again = rig.send(&watch, FIFTH, stop_task(JOB_CALL)).await;
        assert!(refused_with(RejectCode::NotRunning, &again), "{again:?}");

        let heard = rig.heard(&mut watch).await;
        assert_eq!(heard, format!("{JOB_CALL} of {PLUGIN}"));
    }

    /// The plugins' registry has no such task, so nobody names a plugin.
    #[tokio::test]
    async fn a_subagent_the_run_waits_for_is_stopped_once_and_the_plugins_hear_of_it() {
        let turns = vec![
            Turn::tool(DELEGATE_CALL, DELEGATE, json!({})),
            job(""),
            Turn::Text(REPLY),
            Turn::tool(HEARD_CALL, HEARD, json!({})),
            Turn::Text(REPLY),
        ];
        let (rig, mut watch) = Rig::new(turns, BackgroundMode::Detached).await;
        movable(&mut watch).await;

        let stopped = rig.send(&watch, SECOND, stop_task(DELEGATE_CALL)).await;
        assert_eq!(stopped, Ok(CommandAck::Accepted));
        let again = rig.send(&watch, THIRD, stop_task(DELEGATE_CALL)).await;
        assert!(refused_with(RejectCode::NotRunning, &again), "{again:?}");
        let heard = rig.heard(&mut watch).await;
        assert_eq!(heard, format!("{DELEGATE_CALL} of nil"));
    }

    /// Its handler returned long ago, so nothing but its own id names it.
    #[tokio::test]
    async fn a_session_beside_the_chat_is_stopped() {
        let turns = vec![
            Turn::tool(BESIDE_CALL, BESIDE, json!({})),
            Turn::Stall(REPLY),
            Turn::Stall(REPLY),
        ];
        let (rig, mut watch) = Rig::new(turns, BackgroundMode::Detached).await;
        let opened = |event: &Sequenced| match &event.event {
            SessionEvent::Subagent { origin, .. } => Some(origin.clone()),
            _ => None,
        };
        let own = find(&mut watch, opened).await;
        let call = own.parent_tool_call.0;
        let stopped = rig.send(&watch, SECOND, stop_task(&call)).await;
        assert_eq!(stopped, Ok(CommandAck::Accepted));
        let ended = |event: &Sequenced| match &event.event {
            SessionEvent::Subagent { ended, .. } => ended.clone(),
            _ => None,
        };
        let end = find(&mut watch, ended).await;
        assert_eq!(end.status, SubagentStatus::Cancelled);
        let again = rig.send(&watch, THIRD, stop_task(&call)).await;
        assert!(refused_with(RejectCode::NotRunning, &again), "{again:?}");
    }

    /// Its input ended, so the session only waits for the job. The result of a job
    /// nobody stopped would start another run.
    #[tokio::test]
    async fn a_stop_wakes_no_run_and_lets_the_session_end() {
        let keep_alive = BackgroundMode::KeepAlive {
            wait_ms: KEEP_ALIVE_MS,
        };
        let (rig, mut watch) = Rig::new(job_of(false), keep_alive).await;
        movable(&mut watch).await;
        rig.send(&watch, SECOND, move_call(JOB_CALL)).await.unwrap();
        timeout(HANG_GUARD, watch.run_ended()).await.expect(HUNG);
        rig.send(&watch, THIRD, Command::EndInput).await.unwrap();

        let stopped = rig.send(&watch, FOURTH, stop_task(JOB_CALL)).await;
        assert_eq!(stopped, Ok(CommandAck::Accepted));
        let ended = |event: &Sequenced| {
            matches!(event.event, SessionEvent::SessionEnded { .. }).then_some(())
        };
        find(&mut watch, ended).await;
        assert_eq!(watch.view.root.runs.len(), 1, "{WOKEN}");
    }

    #[test_case(true ; "with_plugins")]
    #[test_case(false ; "without")]
    #[tokio::test]
    async fn only_a_host_with_plugins_lists_the_commands(has_plugins: bool) {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let lua = LuaHost::shared(EventHandle::disconnected_for_test());
        let host = LocalHost::new(HostParams {
            lua: has_plugins.then_some(lua),
            ..HostParams::attached(storage)
        });
        for key in [feature::BACKGROUND, feature::TASK_STOP] {
            assert_eq!(host.info().features.contains_key(key), has_plugins, "{key}");
        }
    }
}
