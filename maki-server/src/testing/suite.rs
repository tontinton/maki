//! The `SessionApi` contract, one [`Case`] per behaviour. Each runs on a host
//! built with [`Case::settings`], whose sessions answer from
//! [`Case::script`]. Nothing here sleeps: a case waits for the event it
//! needs, and a held response stands in for a slow model. Run the cases on
//! tokio's paused clock, so a `deny_after` passes as soon as the host idles.

use std::path::Path;
use std::time::Duration;

use futures::StreamExt;
use futures::future::join;
use maki_agent::permissions::PermissionAnswer as AgentAnswer;
use maki_config::UnattendedAsks;
use maki_protocol::{
    ApiError, Ask, AskAnswer, AskId, AskKinds, AskResolver, Attendance, BackgroundMode,
    CancelTarget, ClientInfo, Command, CommandAck, CommandKey, DoneReason, EndReason, EventStream,
    ExcludedTools, ListFilter, LogEpoch, OpenSession, Origin, PermissionAnswer, PermissionAsk,
    Policy, PromptInput, QuestionMode, QueueItemId, RejectCode, ResumePoint, RunCause, RunId,
    RunOutcome, Seq, Sequenced, SessionApi, SessionEvent, SessionId, SessionInfo, SessionTotals,
    SessionView, SubscribeRequest, Subscriber, Subscription, SubscriptionId, ToolCall, ToolStatus,
    UiSupport, feature,
};
use serde_json::json;

use super::provider::Turn;
use super::tools::{
    ANSWERABLE_FIELD, DELEGATE_TOOL, GUARDED_RAN, GUARDED_TOOL, NO_ANSWER, SUBAGENT_CALL,
    TARGET_FIELD,
};
use crate::host::HostSettings;

const FIRST: &str = "k-1";
const SECOND: &str = "k-2";
const THIRD: &str = "k-3";
const FOURTH: &str = "k-4";
const PROMPT: &str = "do the thing";
const DRAFT: &str = "half a thought";
const REPLY: &str = "done";
const THINKING: &str = "thinking it over";
const GUARDED_CALL: &str = "toolu_guarded";
const SECOND_GUARDED_CALL: &str = "toolu_guarded_again";
const DELEGATE_CALL: &str = "toolu_delegate";
const TARGET: &str = "notes.txt";
const CLIENT: &str = "api-suite";
const TYPE_FIELD: &str = "type";
const FUTURE_COMMAND: &str = "_sh.maki/from_a_newer_client";
const SHELL_COMMAND: &str = "ls";
const OPEN_FAILED: &str = "opening a session must succeed";
const SUBSCRIBE_FAILED: &str = "subscribing must succeed";
const SEND_FAILED: &str = "the command must be accepted";
const CLOSE_FAILED: &str = "closing an open session must succeed";
const DETACH_FAILED: &str = "detaching an attached subscription must succeed";
const STREAM_ENDED: &str = "the stream ended before the event the case waits for";
const SEQ_NOT_INCREASING: &str = "live events carry increasing seqs";
const NO_SUCH_CALL: &str = "the run reported no such call";
const NOT_ASKED: &str = "the run ended without asking";
const NO_CATCH_UP: &str = "a subscription starts with its catch-up";
const LIST_FAILED: &str = "listing live sessions must succeed";
const NOT_LISTED: &str = "a live session is listed";
const RACE_UNDECIDED: &str = "exactly one answer wins the race";
const RESUME_DIVERGED: &str = "a resume folds to the view of a client that stayed";
const STALE_EPOCH: &str = "an epoch of another host";
const DRAFT_KEY: &str = "draft";
/// Long on the scripted model's clock, which the paused runtime skips.
const DENY_AFTER: Duration = Duration::from_secs(10 * 60);
/// Small, so a subscriber that stops reading overflows in a few commands.
const SLOW_FEED_CAPACITY: usize = 8;

/// The behaviours every `SessionApi` host must show.
#[derive(Debug, Clone, Copy)]
pub enum Case {
    PromptRunEndsWithTotals,
    KeyActsOnce,
    CancelQueuedItemThenRun,
    PermissionIsForwarded,
    AutoAllowPersistsNothing,
    SubagentAskCarriesOrigin,
    NestedAskWithoutChannelIsDenied,
    EndInputDrainsTheQueue,
    DetachIsFinal,
    UnknownCommandIsUnsupported,
    SeveralSubscribersShareOneLog,
    AnswerRaceFirstWins,
    AutoAllowAnswersOnlyItsOwnRuns,
    UnattendedAskWaits,
    UnrenderedAskWaits,
    UnattendedAskDeniedAfter,
    DroppedStreamRebinds,
    ResumeFromEverySeq,
    SlowSubscriberResumes,
}

impl Case {
    /// What the model answers, request by request.
    pub fn script(self) -> Vec<Turn> {
        match self {
            Self::PromptRunEndsWithTotals | Self::KeyActsOnce => vec![Turn::Text(REPLY)],
            Self::CancelQueuedItemThenRun => vec![Turn::Stall(THINKING)],
            Self::PermissionIsForwarded => guarded_then_reply(GUARDED_CALL).into(),
            Self::AutoAllowPersistsNothing => guarded_then_reply(GUARDED_CALL)
                .into_iter()
                .chain(guarded_then_reply(SECOND_GUARDED_CALL))
                .collect(),
            Self::SubagentAskCarriesOrigin => delegate_then_reply(true).into(),
            Self::NestedAskWithoutChannelIsDenied => delegate_then_reply(false).into(),
            Self::EndInputDrainsTheQueue => vec![Turn::Text(REPLY), Turn::Text(REPLY)],
            Self::DetachIsFinal
            | Self::UnknownCommandIsUnsupported
            | Self::SlowSubscriberResumes => Vec::new(),
            Self::SeveralSubscribersShareOneLog => vec![Turn::Text(REPLY)],
            Self::AnswerRaceFirstWins
            | Self::UnattendedAskWaits
            | Self::UnrenderedAskWaits
            | Self::UnattendedAskDeniedAfter
            | Self::DroppedStreamRebinds
            | Self::ResumeFromEverySeq => guarded_then_reply(GUARDED_CALL).into(),
            Self::AutoAllowAnswersOnlyItsOwnRuns => guarded_then_reply(GUARDED_CALL)
                .into_iter()
                .chain(guarded_then_reply(SECOND_GUARDED_CALL))
                .collect(),
        }
    }

    /// How the host the case runs on treats its subscribers.
    pub fn settings(self) -> HostSettings {
        match self {
            Self::UnattendedAskDeniedAfter => HostSettings {
                unattended_asks: UnattendedAsks::DenyAfter(DENY_AFTER),
                ..HostSettings::default()
            },
            Self::SlowSubscriberResumes => HostSettings {
                feed_capacity: SLOW_FEED_CAPACITY,
                ..HostSettings::default()
            },
            _ => HostSettings::default(),
        }
    }

    /// `cwd` is where the host opens the case's session.
    pub async fn run(self, api: &dyn SessionApi, cwd: &Path) {
        match self {
            Self::PromptRunEndsWithTotals => prompt_run_ends_with_totals(api, cwd).await,
            Self::KeyActsOnce => key_acts_once(api, cwd).await,
            Self::CancelQueuedItemThenRun => cancel_queued_item_then_run(api, cwd).await,
            Self::PermissionIsForwarded => permission_is_forwarded(api, cwd).await,
            Self::AutoAllowPersistsNothing => auto_allow_persists_nothing(api, cwd).await,
            Self::SubagentAskCarriesOrigin => subagent_ask_carries_origin(api, cwd).await,
            Self::NestedAskWithoutChannelIsDenied => {
                nested_ask_without_channel_is_denied(api, cwd).await;
            }
            Self::EndInputDrainsTheQueue => end_input_drains_the_queue(api, cwd).await,
            Self::DetachIsFinal => detach_is_final(api, cwd).await,
            Self::UnknownCommandIsUnsupported => unknown_command_is_unsupported(api, cwd).await,
            Self::SeveralSubscribersShareOneLog => {
                several_subscribers_share_one_log(api, cwd).await;
            }
            Self::AnswerRaceFirstWins => answer_race_first_wins(api, cwd).await,
            Self::AutoAllowAnswersOnlyItsOwnRuns => {
                auto_allow_answers_only_its_own_runs(api, cwd).await;
            }
            Self::UnattendedAskWaits => {
                let unattended = subscriber(Attendance::Unattended, permissions());
                unattended_ask_waits(api, cwd, unattended).await;
            }
            Self::UnrenderedAskWaits => {
                let renders_nothing = subscriber(Attendance::Interactive, AskKinds::default());
                unattended_ask_waits(api, cwd, renders_nothing).await;
            }
            Self::UnattendedAskDeniedAfter => unattended_ask_denied_after(api, cwd).await,
            Self::DroppedStreamRebinds => dropped_stream_rebinds(api, cwd).await,
            Self::ResumeFromEverySeq => resume_from_every_seq(api, cwd).await,
            Self::SlowSubscriberResumes => slow_subscriber_resumes(api, cwd).await,
        }
    }
}

/// A call of the suite's tool that meets the permission prompt.
pub fn guarded_call(call: &'static str) -> Turn {
    Turn::tool(call, GUARDED_TOOL, json!({ TARGET_FIELD: TARGET }))
}

fn guarded_then_reply(call: &'static str) -> [Turn; 2] {
    [guarded_call(call), Turn::Text(REPLY)]
}

fn delegate_then_reply(answerable: bool) -> [Turn; 2] {
    [
        Turn::tool(
            DELEGATE_CALL,
            DELEGATE_TOOL,
            json!({ ANSWERABLE_FIELD: answerable }),
        ),
        Turn::Text(REPLY),
    ]
}

/// One client's subscription. It folds everything it reads, so a client
/// that resumes carries its view over.
struct Watch {
    id: SubscriptionId,
    epoch: LogEpoch,
    events: EventStream,
    /// What the client folded so far, across the subscriptions it resumed.
    view: SessionView,
    /// This subscription's catch-up, `ReplayComplete` last.
    caught_up: Vec<Sequenced>,
    /// The live events read after it.
    seen: Vec<Sequenced>,
}

impl Watch {
    async fn attach(api: &dyn SessionApi, session: &SessionId, subscriber: Subscriber) -> Self {
        let request = subscribe_request(session, subscriber, None, None);
        Self::subscribe(api, request, SessionView::default()).await
    }

    /// `view` is what the client folded before this subscription.
    async fn subscribe(
        api: &dyn SessionApi,
        request: SubscribeRequest,
        mut view: SessionView,
    ) -> Self {
        let Subscription {
            id,
            epoch,
            mut events,
        } = api.subscribe(request).await.expect(SUBSCRIBE_FAILED);
        let mut caught_up = Vec::new();
        while let Some(event) = events.next().await {
            view.apply(&event);
            let complete = matches!(event.event, SessionEvent::ReplayComplete);
            caught_up.push(event);
            if complete {
                break;
            }
        }
        Self {
            id,
            epoch,
            events,
            view,
            caught_up,
            seen: Vec::new(),
        }
    }

    /// The seq the catch-up folded up to.
    fn replayed_at(&self) -> Seq {
        self.caught_up.last().expect(NO_CATCH_UP).seq
    }

    fn resume_point(&self) -> ResumePoint {
        let last = self
            .seen
            .last()
            .or(self.caught_up.last())
            .expect(NO_CATCH_UP);
        ResumePoint {
            epoch: self.epoch.clone(),
            seq: last.seq,
        }
    }

    /// The fold of what this subscription read up to `seq`, for a client
    /// that never resumed.
    fn view_at(&self, seq: Seq) -> SessionView {
        let mut view = SessionView::default();
        for event in self.caught_up.iter().chain(&self.seen) {
            if event.seq <= seq {
                view.apply(event);
            }
        }
        view
    }

    /// Drops the stream, as a lost connection does, and keeps what the
    /// client needs to come back.
    fn drop_stream(self) -> (SubscriptionId, ResumePoint, SessionView) {
        let resume = self.resume_point();
        (self.id, resume, self.view)
    }

    async fn find<T>(&mut self, pick: impl Fn(&Sequenced) -> Option<T>) -> T {
        loop {
            let event = self.events.next().await.expect(STREAM_ENDED);
            if let Some(last) = self.seen.last() {
                assert!(event.seq > last.seq, "{SEQ_NOT_INCREASING}: {event:?}");
            }
            self.view.apply(&event);
            let picked = pick(&event);
            self.seen.push(event);
            if let Some(picked) = picked {
                return picked;
            }
        }
    }

    async fn read_to(&mut self, seq: Seq) {
        if self.resume_point().seq < seq {
            self.find(|event| (event.seq >= seq).then_some(())).await;
        }
    }

    /// The root run that ends next.
    async fn run_ended(&mut self) -> (RunOutcome, SessionTotals) {
        self.find(|event| match &event.event {
            SessionEvent::RunEnded {
                outcome, totals, ..
            } if event.origin.is_none() => Some((outcome.clone(), totals.clone())),
            _ => None,
        })
        .await
    }

    /// The next permission ask, before its run ends.
    async fn ask(&mut self) -> (Sequenced, AskId, Box<PermissionAsk>) {
        self.find(|event| match &event.event {
            SessionEvent::Ask {
                id,
                ask: Ask::Permission(permission),
            } => Some(Some((event.clone(), id.clone(), permission.clone()))),
            SessionEvent::RunEnded { .. } if event.origin.is_none() => Some(None),
            _ => None,
        })
        .await
        .expect(NOT_ASKED)
    }

    /// Who answered `id`, once it is resolved.
    async fn resolved(&mut self, id: &AskId) -> (AskResolver, Option<SubscriptionId>) {
        self.find(|event| match &event.event {
            SessionEvent::AskResolved { id: resolved, by } if resolved == id => {
                Some((by.clone(), event.by.clone()))
            }
            _ => None,
        })
        .await
    }

    /// Reads to the end of the stream.
    async fn rest(&mut self) -> &[Sequenced] {
        while let Some(event) = self.events.next().await {
            self.view.apply(&event);
            self.seen.push(event);
        }
        &self.seen
    }

    fn asks(&self) -> usize {
        self.seen
            .iter()
            .filter(|event| matches!(event.event, SessionEvent::Ask { .. }))
            .count()
    }

    fn asked(&self) -> bool {
        self.asks() > 0
    }

    /// The asks the catch-up raised.
    fn pending(&self) -> Vec<AskId> {
        self.caught_up
            .iter()
            .filter_map(|event| match &event.event {
                SessionEvent::Ask { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    fn runs_started(&self) -> usize {
        self.seen
            .iter()
            .filter(|event| event.origin.is_none())
            .filter(|event| matches!(event.event, SessionEvent::RunStarted { .. }))
            .count()
    }

    /// The root call's last reported state.
    fn call(&self, id: &str) -> &ToolCall {
        self.seen
            .iter()
            .rev()
            .filter(|event| event.origin.is_none())
            .find_map(|event| match &event.event {
                SessionEvent::ToolCall { call } if call.id.0 == id => Some(call),
                _ => None,
            })
            .expect(NO_SUCH_CALL)
    }
}

fn policy() -> Policy {
    Policy {
        background: BackgroundMode::Blocking,
        questions: QuestionMode::Excluded,
        tools: ExcludedTools::default(),
    }
}

fn permissions() -> AskKinds {
    AskKinds {
        permission: true,
        ..AskKinds::default()
    }
}

fn subscriber(attendance: Attendance, asks: AskKinds) -> Subscriber {
    Subscriber {
        attendance,
        asks,
        ui: UiSupport::default(),
        client: ClientInfo {
            name: CLIENT.into(),
            version: CLIENT.into(),
        },
    }
}

fn interactive() -> Subscriber {
    subscriber(Attendance::Interactive, permissions())
}

fn subscribe_request(
    session: &SessionId,
    subscriber: Subscriber,
    resume: Option<ResumePoint>,
    rebind: Option<SubscriptionId>,
) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber,
        resume,
        rebind,
    }
}

async fn open(api: &dyn SessionApi, cwd: &Path) -> SessionId {
    opened(api, cwd).await.id
}

async fn opened(api: &dyn SessionApi, cwd: &Path) -> SessionInfo {
    api.open(OpenSession::New {
        cwd: cwd.to_path_buf(),
        policy: policy(),
    })
    .await
    .expect(OPEN_FAILED)
}

fn key(key: &str) -> CommandKey {
    CommandKey(key.into())
}

fn prompt() -> Command {
    Command::Prompt {
        input: PromptInput {
            text: PROMPT.into(),
            images: Vec::new(),
        },
    }
}

fn queued(key: &str) -> CommandAck {
    CommandAck::Queued {
        item: QueueItemId(key.into()),
    }
}

fn answer(ask: &AskId, answer: PermissionAnswer) -> Command {
    Command::Answer {
        ask: ask.clone(),
        answer: AskAnswer::Permission { answer },
    }
}

fn ended_with(events: &[Sequenced], reason: &EndReason, totals: &SessionTotals) -> bool {
    matches!(
        events.last().map(|last| &last.event),
        Some(SessionEvent::SessionEnded { reason: ended, totals: spent, .. })
            if ended == reason && spent == totals
    )
}

async fn prompt_run_ends_with_totals(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    let ack = api.send(&watch.id, key(FIRST), prompt()).await;
    assert_eq!(ack, Ok(queued(FIRST)));
    let queue_by = watch
        .find(|event| match &event.event {
            SessionEvent::Queue { items } if !items.is_empty() => Some(event.by.clone()),
            _ => None,
        })
        .await;
    assert_eq!(queue_by, Some(watch.id.clone()));
    let (cause, run_by) = watch
        .find(|event| match &event.event {
            SessionEvent::RunStarted { cause, .. } => Some((cause.clone(), event.by.clone())),
            _ => None,
        })
        .await;
    assert_eq!(
        cause,
        RunCause::Prompt {
            items: vec![QueueItemId(FIRST.into())]
        }
    );
    assert_eq!(run_by, Some(watch.id.clone()));
    let (outcome, spent) = watch.run_ended().await;
    assert!(
        matches!(
            outcome,
            RunOutcome::Done {
                reason: DoneReason::EndTurn,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_ne!(spent, SessionTotals::default());

    let totals = api.close(session).await.expect(CLOSE_FAILED);
    assert!(ended_with(watch.rest().await, &EndReason::Closed, &totals));
}

/// A resend gets the first ack and acts no more. The same key with another
/// command is refused.
async fn key_acts_once(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    let first = api.send(&watch.id, key(FIRST), prompt()).await;
    let again = api.send(&watch.id, key(FIRST), prompt()).await;
    let draft = Command::SetDraft { text: DRAFT.into() };
    let reused = api.send(&watch.id, key(FIRST), draft).await;
    assert_eq!(first, Ok(queued(FIRST)));
    assert_eq!(again, first);
    assert!(
        matches!(
            reused,
            Err(ApiError::Rejected {
                code: RejectCode::KeyReused,
                ..
            })
        ),
        "{reused:?}"
    );
    watch.run_ended().await;

    api.close(session).await.expect(CLOSE_FAILED);
    watch.rest().await;
    assert_eq!(watch.runs_started(), 1);
}

/// An item cancelled while queued never runs, and a cancel names its run.
async fn cancel_queued_item_then_run(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let run: RunId = watch
        .find(|event| match &event.event {
            SessionEvent::RunStarted { run, .. } if event.origin.is_none() => Some(run.clone()),
            _ => None,
        })
        .await;
    watch
        .find(|event| matches!(event.event, SessionEvent::MessageChunk { .. }).then_some(()))
        .await;

    let queued_second = api.send(&watch.id, key(SECOND), prompt()).await;
    assert_eq!(queued_second, Ok(queued(SECOND)));
    let cancel_item = Command::Cancel {
        target: CancelTarget::Item {
            item: QueueItemId(SECOND.into()),
        },
    };
    api.send(&watch.id, key(THIRD), cancel_item)
        .await
        .expect(SEND_FAILED);
    watch
        .find(|event| match &event.event {
            SessionEvent::Queue { items } if items.is_empty() => Some(()),
            _ => None,
        })
        .await;

    let cancel_run = Command::Cancel {
        target: CancelTarget::Run { run },
    };
    api.send(&watch.id, key(FOURTH), cancel_run)
        .await
        .expect(SEND_FAILED);
    let (outcome, _) = watch.run_ended().await;
    assert!(
        matches!(
            outcome,
            RunOutcome::Done {
                reason: DoneReason::Cancelled,
                ..
            }
        ),
        "{outcome:?}"
    );

    api.close(session).await.expect(CLOSE_FAILED);
    watch.rest().await;
    assert_eq!(watch.runs_started(), 1);
}

async fn permission_is_forwarded(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (asked, id, permission) = watch.ask().await;
    assert_eq!(asked.origin, None);
    assert_eq!(permission.tool, GUARDED_TOOL);
    assert_eq!(permission.tool_call.0, GUARDED_CALL);
    assert_eq!(permission.raw_input, json!({ TARGET_FIELD: TARGET }));
    assert_eq!(permission.origin, None);

    let allow = answer(&id, PermissionAnswer::AllowOnce);
    api.send(&watch.id, key(SECOND), allow.clone())
        .await
        .expect(SEND_FAILED);
    let resolved_by = watch
        .find(|event| match &event.event {
            SessionEvent::AskResolved {
                id: resolved,
                by: AskResolver::Answered,
            } if *resolved == id => Some(event.by.clone()),
            _ => None,
        })
        .await;
    assert_eq!(resolved_by, Some(watch.id.clone()));
    watch.run_ended().await;
    let guarded = watch.call(GUARDED_CALL);
    assert_eq!(guarded.status, ToolStatus::Done);
    let output = guarded.output.as_ref().expect(NO_SUCH_CALL);
    assert!(output.text.contains(GUARDED_RAN), "{output:?}");

    let late = api.send(&watch.id, key(THIRD), allow).await;
    assert!(
        matches!(
            late,
            Err(ApiError::Rejected {
                code: RejectCode::AlreadyResolved,
                ..
            })
        ),
        "{late:?}"
    );
    api.close(session).await.expect(CLOSE_FAILED);
}

/// An allow on the subscriber's behalf saves no rule, so the same call asks
/// again once someone is there to answer.
async fn auto_allow_persists_nothing(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut auto = Watch::attach(
        api,
        &session,
        subscriber(Attendance::AutoAllow, permissions()),
    )
    .await;
    api.send(&auto.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    auto.run_ended().await;
    assert!(!auto.asked());
    assert_eq!(auto.call(GUARDED_CALL).status, ToolStatus::Done);
    api.detach(&auto.id).await.expect(DETACH_FAILED);

    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(SECOND), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, permission) = watch.ask().await;
    assert_eq!(permission.tool_call.0, SECOND_GUARDED_CALL);
    api.send(&watch.id, key(THIRD), answer(&id, PermissionAnswer::Deny))
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;

    api.close(session).await.expect(CLOSE_FAILED);
}

/// The ask goes to the root's subscriber, names its subagent, and the
/// answer reaches the subagent's own channel.
async fn subagent_ask_carries_origin(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let origin: Origin = watch
        .find(|event| match &event.event {
            SessionEvent::Subagent { origin, .. } => Some(origin.clone()),
            _ => None,
        })
        .await;
    assert_eq!(origin.parent_tool_call.0, DELEGATE_CALL);
    let (asked, id, permission) = watch.ask().await;
    assert_eq!(asked.origin.as_ref(), Some(&origin));
    assert_eq!(permission.origin.as_ref(), Some(&origin));
    assert_eq!(permission.tool_call.0, SUBAGENT_CALL);

    api.send(
        &watch.id,
        key(SECOND),
        answer(&id, PermissionAnswer::AllowOnce),
    )
    .await
    .expect(SEND_FAILED);
    watch.run_ended().await;
    let output = watch
        .call(DELEGATE_CALL)
        .output
        .as_ref()
        .expect(NO_SUCH_CALL);
    assert!(
        output.text.contains(&AgentAnswer::AllowOnce.encode()),
        "{output:?}"
    );

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A session nested in a subagent denies its own asks, so one that reaches
/// the host is never parked waiting for an answer that cannot arrive.
async fn nested_ask_without_channel_is_denied(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;
    assert!(!watch.asked());
    let output = watch
        .call(DELEGATE_CALL)
        .output
        .as_ref()
        .expect(NO_SUCH_CALL);
    assert!(output.text.contains(NO_ANSWER), "{output:?}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Like `-p`: everything queued runs, then the session ends by itself.
async fn end_input_drains_the_queue(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let unattended = subscriber(Attendance::Unattended, AskKinds::default());
    let mut watch = Watch::attach(api, &session, unattended).await;

    for item in [FIRST, SECOND] {
        let ack = api.send(&watch.id, key(item), prompt()).await;
        assert_eq!(ack, Ok(queued(item)));
    }
    let ended = api.send(&watch.id, key(THIRD), Command::EndInput).await;
    assert_eq!(ended, Ok(CommandAck::Accepted));

    let events = watch.rest().await;
    let runs_ended = events
        .iter()
        .filter(|event| event.origin.is_none())
        .filter(|event| matches!(event.event, SessionEvent::RunEnded { .. }))
        .count();
    assert_eq!(runs_ended, 2);
    assert!(matches!(
        events.last().map(|last| &last.event),
        Some(SessionEvent::SessionEnded {
            reason: EndReason::Completed,
            totals,
            ..
        }) if *totals != SessionTotals::default()
    ));
}

/// The stream ends with no `SessionEnded`, and the id is gone for good.
async fn detach_is_final(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.detach(&watch.id).await.expect(DETACH_FAILED);
    let events = watch.rest().await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.event, SessionEvent::SessionEnded { .. }))
    );
    let not_subscribed = ApiError::NotSubscribed {
        subscription: watch.id.clone(),
    };
    assert_eq!(
        api.send(&watch.id, key(FIRST), prompt()).await,
        Err(not_subscribed.clone())
    );
    assert_eq!(api.detach(&watch.id).await, Err(not_subscribed));

    let again = api
        .subscribe(subscribe_request(
            &session,
            interactive(),
            None,
            Some(watch.id.clone()),
        ))
        .await
        .expect(SUBSCRIBE_FAILED);
    assert_ne!(again.id, watch.id);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A command this build cannot name is refused under its wire name, and one
/// whose feature the host does not advertise under that feature's key.
async fn unknown_command_is_unsupported(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    let watch = Watch::attach(api, &info.id, interactive()).await;

    let future = Command::Unknown(json!({ TYPE_FIELD: FUTURE_COMMAND }));
    let refused = api.send(&watch.id, key(FIRST), future).await;
    assert_eq!(refused, Err(unsupported(FUTURE_COMMAND)));
    if !info.host.features.contains_key(feature::SHELL) {
        let shell = Command::Shell {
            command: SHELL_COMMAND.into(),
        };
        let refused = api.send(&watch.id, key(SECOND), shell).await;
        assert_eq!(refused, Err(unsupported(feature::SHELL)));
    }

    api.close(info.id).await.expect(CLOSE_FAILED);
}

fn unsupported(feature: &str) -> ApiError {
    ApiError::Unsupported {
        feature: feature.into(),
    }
}

fn rejected_with(result: &Result<CommandAck, ApiError>, code: &RejectCode) -> bool {
    matches!(result, Err(ApiError::Rejected { code: refused, .. }) if refused == code)
}

async fn needs_input(api: &dyn SessionApi, session: &SessionId) -> bool {
    let live = ListFilter {
        cwd: None,
        live_only: true,
    };
    api.list(live)
        .await
        .expect(LIST_FAILED)
        .into_iter()
        .find(|summary| summary.id == *session)
        .expect(NOT_LISTED)
        .needs_input
}

/// Every subscriber reads the same events under the same seqs, and
/// `Clients` names them all.
async fn several_subscribers_share_one_log(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut first = Watch::attach(api, &session, interactive()).await;
    let mut second = Watch::attach(api, &session, interactive()).await;
    let clients = first
        .find(|event| match &event.event {
            SessionEvent::Clients { clients } if clients.len() > 1 => Some(
                clients
                    .iter()
                    .map(|client| client.subscription.clone())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .await;
    assert_eq!(clients, [first.id.clone(), second.id.clone()]);

    api.send(&second.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    first.run_ended().await;
    second.run_ended().await;
    assert_eq!(first.resume_point().seq, second.resume_point().seq);
    assert_eq!(first.view, second.view);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Two subscribers answer the same ask at once. One wins, the other is
/// told it lost, and both read who answered.
async fn answer_race_first_wins(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut first = Watch::attach(api, &session, interactive()).await;
    let mut second = Watch::attach(api, &session, interactive()).await;
    api.send(&first.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = first.ask().await;
    let (_, also_asked, _) = second.ask().await;
    assert_eq!(also_asked, id);

    let raced = join(
        api.send(
            &first.id,
            key(SECOND),
            answer(&id, PermissionAnswer::AllowOnce),
        ),
        api.send(&second.id, key(THIRD), answer(&id, PermissionAnswer::Deny)),
    )
    .await;
    let winner = match &raced {
        (Ok(_), lost) if rejected_with(lost, &RejectCode::AlreadyResolved) => first.id.clone(),
        (lost, Ok(_)) if rejected_with(lost, &RejectCode::AlreadyResolved) => second.id.clone(),
        _ => panic!("{RACE_UNDECIDED}: {raced:?}"),
    };
    for watch in [&mut first, &mut second] {
        let resolved = watch.resolved(&id).await;
        assert_eq!(resolved, (AskResolver::Answered, Some(winner.clone())));
    }

    first.run_ended().await;
    api.close(session).await.expect(CLOSE_FAILED);
}

/// An `AutoAllow` subscriber allows the permissions of its own runs only.
/// A run another subscriber started asks that one (decision 5).
async fn auto_allow_answers_only_its_own_runs(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut tui = Watch::attach(api, &session, interactive()).await;
    let auto_allow = subscriber(Attendance::AutoAllow, permissions());
    let mut auto = Watch::attach(api, &session, auto_allow).await;

    api.send(&tui.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, permission) = tui.ask().await;
    assert_eq!(permission.tool_call.0, GUARDED_CALL);
    api.send(&tui.id, key(SECOND), answer(&id, PermissionAnswer::Deny))
        .await
        .expect(SEND_FAILED);
    assert_eq!(
        tui.resolved(&id).await,
        (AskResolver::Answered, Some(tui.id.clone()))
    );
    tui.run_ended().await;
    assert_eq!(tui.call(GUARDED_CALL).status, ToolStatus::Error);
    auto.run_ended().await;

    api.send(&auto.id, key(THIRD), prompt())
        .await
        .expect(SEND_FAILED);
    auto.run_ended().await;
    assert_eq!(auto.asks(), 1);
    assert_eq!(auto.call(SECOND_GUARDED_CALL).status, ToolStatus::Done);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// An ask nobody attached answers waits, even with nobody attached at all,
/// and the session says it needs input. Whoever attaches and renders it
/// finds it in the catch-up and answers it.
async fn unattended_ask_waits(api: &dyn SessionApi, cwd: &Path, starter: Subscriber) {
    let session = open(api, cwd).await;
    let mut started = Watch::attach(api, &session, starter).await;
    api.send(&started.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = started.ask().await;
    assert!(needs_input(api, &session).await);
    api.detach(&started.id).await.expect(DETACH_FAILED);
    assert!(needs_input(api, &session).await);

    let mut returning = Watch::attach(api, &session, interactive()).await;
    assert_eq!(returning.pending(), [id.clone()]);
    assert!(!needs_input(api, &session).await);
    api.send(
        &returning.id,
        key(SECOND),
        answer(&id, PermissionAnswer::AllowOnce),
    )
    .await
    .expect(SEND_FAILED);
    returning.run_ended().await;
    assert_eq!(returning.call(GUARDED_CALL).status, ToolStatus::Done);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Once the last subscriber that answers it leaves, `deny_after` runs, and
/// the ask is denied as unattended. The run goes on. An `AutoAllow` script
/// still attached attends only its own runs, so it changes none of that.
async fn unattended_ask_denied_after(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut starter = Watch::attach(api, &session, interactive()).await;
    let script = subscriber(Attendance::AutoAllow, permissions());
    let mut observer = Watch::attach(api, &session, script).await;
    api.send(&starter.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = starter.ask().await;
    assert!(!needs_input(api, &session).await);
    api.detach(&starter.id).await.expect(DETACH_FAILED);
    assert!(needs_input(api, &session).await);

    assert_eq!(observer.resolved(&id).await, (AskResolver::Timeout, None));
    let (outcome, _) = observer.run_ended().await;
    assert!(matches!(outcome, RunOutcome::Done { .. }), "{outcome:?}");
    assert_eq!(observer.call(GUARDED_CALL).status, ToolStatus::Error);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A lost stream keeps its subscription for the grace period: its ask
/// still counts as attended, and a rebind from its last seq takes the same
/// id over with nothing missed (decision 15).
async fn dropped_stream_rebinds(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = watch.ask().await;
    let (subscription, resume, view) = watch.drop_stream();
    assert!(!needs_input(api, &session).await);

    let request = subscribe_request(
        &session,
        interactive(),
        Some(resume),
        Some(subscription.clone()),
    );
    let mut back = Watch::subscribe(api, request, view).await;
    assert_eq!(back.id, subscription);
    api.send(
        &back.id,
        key(SECOND),
        answer(&id, PermissionAnswer::AllowOnce),
    )
    .await
    .expect(SEND_FAILED);
    back.run_ended().await;
    assert_eq!(back.call(GUARDED_CALL).status, ToolStatus::Done);

    let watching = subscriber(Attendance::Unattended, AskKinds::default());
    let fresh = Watch::attach(api, &session, watching).await;
    back.read_to(fresh.replayed_at()).await;
    assert_eq!(back.view, fresh.view, "{RESUME_DIVERGED}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A client that drops after any seq and resumes there folds to the view
/// of one that stayed. So does one whose resume point the host cannot
/// serve, from the prefix (decision 21).
async fn resume_from_every_seq(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut stayed = Watch::attach(api, &session, interactive()).await;
    api.send(&stayed.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = stayed.ask().await;
    api.send(
        &stayed.id,
        key(SECOND),
        answer(&id, PermissionAnswer::AllowOnce),
    )
    .await
    .expect(SEND_FAILED);
    stayed.run_ended().await;

    let watching = subscriber(Attendance::Unattended, AskKinds::default());
    let first = stayed.replayed_at().0;
    let last = stayed.resume_point().seq.0;
    for dropped_at in first..=last {
        let resume = ResumePoint {
            epoch: stayed.epoch.clone(),
            seq: Seq(dropped_at),
        };
        let request = subscribe_request(&session, watching.clone(), Some(resume), None);
        let resumed = Watch::subscribe(api, request, stayed.view_at(Seq(dropped_at))).await;
        stayed.read_to(resumed.replayed_at()).await;
        assert_eq!(
            resumed.view, stayed.view,
            "{RESUME_DIVERGED} at {dropped_at}"
        );
        api.detach(&resumed.id).await.expect(DETACH_FAILED);
    }

    let unservable = [
        ResumePoint {
            epoch: LogEpoch(STALE_EPOCH.into()),
            seq: Seq(last),
        },
        ResumePoint {
            epoch: stayed.epoch.clone(),
            seq: Seq(u64::MAX),
        },
    ];
    for resume in unservable {
        let request = subscribe_request(&session, watching.clone(), Some(resume), None);
        let fresh = Watch::subscribe(api, request, SessionView::default()).await;
        stayed.read_to(fresh.replayed_at()).await;
        assert_eq!(fresh.view, stayed.view, "{RESUME_DIVERGED}");
        api.detach(&fresh.id).await.expect(DETACH_FAILED);
    }

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A subscriber that stops reading is dropped instead of buffered: its
/// stream ends without `SessionEnded`, and it resumes and rebinds like
/// after a lost connection.
async fn slow_subscriber_resumes(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut reader = Watch::attach(api, &session, interactive()).await;
    let mut slow = Watch::attach(api, &session, interactive()).await;
    for nth in 0..=SLOW_FEED_CAPACITY {
        let draft = Command::SetDraft {
            text: format!("{DRAFT} {nth}"),
        };
        api.send(&reader.id, key(&format!("{DRAFT_KEY}-{nth}")), draft)
            .await
            .expect(SEND_FAILED);
        reader
            .find(|event| matches!(event.event, SessionEvent::Draft { .. }).then_some(()))
            .await;
    }

    let read = slow.rest().await;
    assert!(
        !read
            .iter()
            .any(|event| matches!(event.event, SessionEvent::SessionEnded { .. }))
    );
    let (subscription, resume, view) = slow.drop_stream();
    let request = subscribe_request(
        &session,
        interactive(),
        Some(resume),
        Some(subscription.clone()),
    );
    let back = Watch::subscribe(api, request, view).await;
    assert_eq!(back.id, subscription);
    reader.read_to(back.replayed_at()).await;
    assert_eq!(back.view, reader.view, "{RESUME_DIVERGED}");

    api.close(session).await.expect(CLOSE_FAILED);
}
