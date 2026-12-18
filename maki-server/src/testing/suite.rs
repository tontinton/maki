//! The `SessionApi` contract, one [`Case`] per behaviour. Each runs on a host
//! whose sessions answer from [`Case::script`]. Nothing here sleeps: a case
//! waits for the event it needs, and a held response stands in for a slow
//! model.

use std::path::Path;

use futures::StreamExt;
use maki_agent::permissions::PermissionAnswer as AgentAnswer;
use maki_protocol::{
    ApiError, Ask, AskAnswer, AskId, AskKinds, AskResolver, Attendance, BackgroundMode,
    CancelTarget, ClientInfo, Command, CommandAck, CommandKey, DoneReason, EndReason, EventStream,
    ExcludedTools, OpenSession, Origin, PermissionAnswer, PermissionAsk, Policy, PromptInput,
    QuestionMode, QueueItemId, RejectCode, RunCause, RunId, RunOutcome, Sequenced, SessionApi,
    SessionEvent, SessionId, SessionInfo, SessionTotals, SubscribeRequest, Subscriber,
    Subscription, SubscriptionId, ToolCall, ToolStatus, UiSupport, feature,
};
use serde_json::json;

use super::provider::Turn;
use super::tools::{
    ANSWERABLE_FIELD, DELEGATE_TOOL, GUARDED_RAN, GUARDED_TOOL, NO_ANSWER, SUBAGENT_CALL,
    TARGET_FIELD,
};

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
            Self::DetachIsFinal | Self::UnknownCommandIsUnsupported => Vec::new(),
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
        }
    }
}

/// What a host does until WP10 lets asks wait per `unattended_asks` and
/// several subscribers attach. Kept out of [`Case`], since a host past WP10
/// does otherwise.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum Interim {
    UnattendedDeniesPermission,
    UnrenderablePermissionIsDenied,
    SecondSubscriberIsUnsupported,
}

#[cfg(test)]
impl Interim {
    pub(crate) fn script(self) -> Vec<Turn> {
        match self {
            Self::UnattendedDeniesPermission | Self::UnrenderablePermissionIsDenied => {
                guarded_then_reply(GUARDED_CALL).into()
            }
            Self::SecondSubscriberIsUnsupported => Vec::new(),
        }
    }

    pub(crate) async fn run(self, api: &dyn SessionApi, cwd: &Path) {
        match self {
            Self::UnattendedDeniesPermission => {
                permission_is_denied(api, cwd, subscriber(Attendance::Unattended, permissions()))
                    .await;
            }
            Self::UnrenderablePermissionIsDenied => {
                let renders_nothing = subscriber(Attendance::Interactive, AskKinds::default());
                permission_is_denied(api, cwd, renders_nothing).await;
            }
            Self::SecondSubscriberIsUnsupported => second_subscriber_is_unsupported(api, cwd).await,
        }
    }
}

fn guarded_then_reply(call: &'static str) -> [Turn; 2] {
    [
        Turn::tool(call, GUARDED_TOOL, json!({ TARGET_FIELD: TARGET })),
        Turn::Text(REPLY),
    ]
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

/// One subscription, read past its catch-up. Every live event it returned
/// is kept in `seen`.
struct Watch {
    id: SubscriptionId,
    events: EventStream,
    seen: Vec<Sequenced>,
}

impl Watch {
    async fn attach(api: &dyn SessionApi, session: &SessionId, subscriber: Subscriber) -> Self {
        let Subscription { id, mut events, .. } = api
            .subscribe(subscribe_request(session, subscriber, None))
            .await
            .expect(SUBSCRIBE_FAILED);
        while let Some(event) = events.next().await {
            if matches!(event.event, SessionEvent::ReplayComplete) {
                break;
            }
        }
        Self {
            id,
            events,
            seen: Vec::new(),
        }
    }

    async fn find<T>(&mut self, pick: impl Fn(&Sequenced) -> Option<T>) -> T {
        loop {
            let event = self.events.next().await.expect(STREAM_ENDED);
            if let Some(last) = self.seen.last() {
                assert!(event.seq > last.seq, "{SEQ_NOT_INCREASING}: {event:?}");
            }
            let picked = pick(&event);
            self.seen.push(event);
            if let Some(picked) = picked {
                return picked;
            }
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

    async fn ask(&mut self) -> (Sequenced, AskId, Box<PermissionAsk>) {
        self.find(|event| match &event.event {
            SessionEvent::Ask {
                id,
                ask: Ask::Permission(permission),
            } => Some((event.clone(), id.clone(), permission.clone())),
            _ => None,
        })
        .await
    }

    /// Reads to the end of the stream.
    async fn rest(&mut self) -> &[Sequenced] {
        while let Some(event) = self.events.next().await {
            self.seen.push(event);
        }
        &self.seen
    }

    fn asked(&self) -> bool {
        self.seen
            .iter()
            .any(|event| matches!(event.event, SessionEvent::Ask { .. }))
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
    rebind: Option<SubscriptionId>,
) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber,
        resume: None,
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

/// Nobody is asked, the call fails, and the run goes on.
#[cfg(test)]
async fn permission_is_denied(api: &dyn SessionApi, cwd: &Path, subscriber: Subscriber) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, subscriber).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (outcome, _) = watch.run_ended().await;
    assert!(matches!(outcome, RunOutcome::Done { .. }), "{outcome:?}");
    assert!(!watch.asked());
    assert_eq!(watch.call(GUARDED_CALL).status, ToolStatus::Error);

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

#[cfg(test)]
async fn second_subscriber_is_unsupported(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let _first = Watch::attach(api, &session, interactive()).await;

    let second = api
        .subscribe(subscribe_request(&session, interactive(), None))
        .await;
    assert_eq!(
        second.err(),
        Some(unsupported(feature::SEVERAL_SUBSCRIBERS))
    );

    api.close(session).await.expect(CLOSE_FAILED);
}
