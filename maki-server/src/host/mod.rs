//! `SessionApi` in process. Each open session runs on its own [`Driver`]
//! task, and the API reaches it with [`Request`]s, so the view, the queue,
//! the asks and who is attached change in one place and in one order.
//!
//! A session takes any number of subscribers. Each resumes from its log
//! within the epoch, or gets the prefix the fold builds. A stream that
//! drops keeps its subscription for [`HostSettings::rebind_grace`].

mod acks;
mod driver;
mod log;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use maki_agent::headless::{Connector, SessionSetup};
use maki_agent::session::{Resumed, StoredSession};
use maki_agent::tools::{LocalTool, LocalTools, QUESTION_TOOL_NAME};
use maki_agent::{AgentMode, SessionEndReason};
use maki_config::UnattendedAsks;
use maki_protocol::{
    ApiError, Attendance, Command, CommandAck, CommandKey, Cursor, EndReason, HostInfo, ListFilter,
    LiveState, OpenSession, Policy, QuestionMode, RejectCode, ResumePoint, SessionApi, SessionId,
    SessionInfo, SessionSummary, SessionTotals, SubscribeRequest, Subscriber, Subscription,
    SubscriptionId, feature,
};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::{SessionClaim, SessionError};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedSender, WeakUnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task;

use self::driver::{Driver, Opening};
use crate::asks::question_tool;
use crate::lua::LuaHost;
use crate::runtime::{RuntimeParams, SessionRuntime};
use crate::services::trust;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const FEATURE_VERSION: u32 = 1;
/// What this host does beyond what every host does.
const FEATURES: &[&str] = &[
    feature::FORK,
    feature::COMPACT,
    feature::SET_DRAFT,
    feature::CONFIG_MODEL,
    feature::CONFIG_MODE,
    feature::CONFIG_YOLO,
    feature::SEVERAL_SUBSCRIBERS,
];
const MS_PER_SECOND: u64 = 1000;
const NOT_SAVED_YET: &str = "the cursor is past what the session saved so far";
const NOT_OPEN_HERE: &str = "a fork resolves its cursor against the session open in this host";
/// Long enough to ride out a reconnect or a laptop lid, short enough that
/// a client that never comes back hands its asks on.
const DEFAULT_REBIND_GRACE: Duration = Duration::from_secs(5 * 60);
/// Live events a subscriber may fall behind. A streaming turn sends a few
/// per token, so a reader that pauses for seconds stays well under it.
const DEFAULT_FEED_CAPACITY: usize = 4096;
/// Many times the feed, so a subscriber dropped for falling behind still
/// resumes from the log rather than the prefix.
const DEFAULT_RETAINED_EVENTS: usize = 64 * 1024;
/// What one session's log may hold on to, measured on the wire.
const DEFAULT_RETAINED_BYTES: usize = 32 * 1024 * 1024;

/// Builds what a session runs on: model, tools, config and the rest of the
/// process's stack. The host owns ids, claims and transcripts, and hands
/// `resumed` and `claim` through for the setup to carry.
#[async_trait]
pub trait SessionFactory: Send + Sync {
    async fn setup(
        &self,
        cwd: &Path,
        resumed: Resumed,
        claim: SessionClaim,
    ) -> Result<SessionSetup, ApiError>;

    /// What the sessions' models talk to, `None` for the providers the
    /// process registered.
    fn connector(&self) -> Option<Arc<dyn Connector>> {
        None
    }
}

pub struct HostParams {
    pub factory: Arc<dyn SessionFactory>,
    pub storage: StateDir,
    /// `None` runs sessions no plugin hears of.
    pub lua: Option<LuaHost>,
    pub settings: HostSettings,
}

impl HostParams {
    /// What every host needs. The rest defaults: no plugins and
    /// [`HostSettings::default`], so a caller names only what it changes.
    pub fn new(factory: Arc<dyn SessionFactory>, storage: StateDir) -> Self {
        Self {
            factory,
            storage,
            lua: None,
            settings: HostSettings::default(),
        }
    }
}

/// How a host treats its subscribers. None of it is on the wire.
#[derive(Debug, Clone)]
pub struct HostSettings {
    /// What an ask nobody attached answers does (decision 7). A process
    /// nobody can attach to (`maki -p`) denies at once with a zero
    /// `deny_after`.
    pub unattended_asks: UnattendedAsks,
    /// How long a subscription whose stream dropped stays in `Clients`,
    /// rebindable and attending its asks (decision 15).
    pub rebind_grace: Duration,
    /// Live events a subscriber may fall behind before the host drops it
    /// (decision 21).
    pub feed_capacity: usize,
    /// The log keeps its newest events within both of these. A resume from
    /// before them gets the prefix instead (decision 21).
    pub retained_events: usize,
    pub retained_bytes: usize,
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            unattended_asks: UnattendedAsks::default(),
            rebind_grace: DEFAULT_REBIND_GRACE,
            feed_capacity: DEFAULT_FEED_CAPACITY,
            retained_events: DEFAULT_RETAINED_EVENTS,
            retained_bytes: DEFAULT_RETAINED_BYTES,
        }
    }
}

/// The host a process runs its own sessions on. Dropping it ends them.
pub struct LocalHost {
    params: HostParams,
    info: HostInfo,
    registry: Arc<Registry>,
}

/// Which sessions and subscriptions a host serves. Each driver removes its
/// own entries, so the maps hold only what is live.
#[derive(Default)]
struct Registry {
    sessions: Mutex<HashMap<SessionId, Hosted>>,
    subscriptions: Mutex<HashMap<SubscriptionId, SessionId>>,
}

impl Registry {
    fn sessions(&self) -> MutexGuard<'_, HashMap<SessionId, Hosted>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn subscriptions(&self) -> MutexGuard<'_, HashMap<SubscriptionId, SessionId>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// A driver's hold on its own registry entries. Weak, so a dropped host
/// still drops every sender, which ends its sessions.
struct Registration {
    registry: Weak<Registry>,
    /// Tells this driver's session entry from one opened under the same id
    /// after it.
    requests: WeakUnboundedSender<Request>,
}

impl Registration {
    fn subscribed(&self, session: &SessionId, subscription: &SubscriptionId) {
        if let Some(registry) = self.registry.upgrade() {
            registry
                .subscriptions()
                .insert(subscription.clone(), session.clone());
        }
    }

    fn unsubscribed(&self, subscription: &SubscriptionId) {
        if let Some(registry) = self.registry.upgrade() {
            registry.subscriptions().remove(subscription);
        }
    }

    fn ended<'a>(
        &self,
        session: &SessionId,
        subscriptions: impl IntoIterator<Item = &'a SubscriptionId>,
    ) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        {
            let mut registered = registry.subscriptions();
            for subscription in subscriptions {
                registered.remove(subscription);
            }
        }
        let Some(own) = self.requests.upgrade() else {
            return;
        };
        let mut sessions = registry.sessions();
        if sessions
            .get(session)
            .is_some_and(|hosted| hosted.requests.same_channel(&own))
        {
            sessions.remove(session);
        }
    }
}

#[derive(Clone)]
struct Hosted {
    cwd: PathBuf,
    requests: UnboundedSender<Request>,
}

impl Hosted {
    fn live(&self) -> bool {
        !self.requests.is_closed()
    }
}

enum Request {
    Subscribe {
        subscriber: Subscriber,
        resume: Option<ResumePoint>,
        rebind: Option<SubscriptionId>,
        reply: oneshot::Sender<Subscription>,
    },
    Command {
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
        reply: oneshot::Sender<Result<CommandAck, ApiError>>,
    },
    Detach {
        subscription: SubscriptionId,
        reply: oneshot::Sender<Result<(), ApiError>>,
    },
    /// Answered with the final totals once the session ended.
    Close {
        plugins: SessionEndReason,
        reason: EndReason,
        reply: oneshot::Sender<SessionTotals>,
    },
    Summary {
        reply: oneshot::Sender<LiveSummary>,
    },
    /// How many messages of the history a fork at the cursor keeps.
    Cut {
        at: Cursor,
        reply: oneshot::Sender<Result<usize, ApiError>>,
    },
}

struct LiveSummary {
    title: Option<String>,
    state: LiveState,
    needs_input: bool,
}

impl LocalHost {
    pub fn new(params: HostParams) -> Self {
        Self {
            params,
            info: HostInfo {
                version: VERSION.into(),
                features: FEATURES
                    .iter()
                    .map(|&key| (key.to_owned(), FEATURE_VERSION))
                    .collect(),
            },
            registry: Arc::default(),
        }
    }

    fn live(&self, id: &SessionId) -> Option<Hosted> {
        self.registry
            .sessions()
            .get(id)
            .filter(|hosted| hosted.live())
            .cloned()
    }

    /// [`Self::live`], or why not: a session in storage has ended, and any
    /// other id names nothing.
    async fn hosted(&self, id: &SessionId) -> Result<Hosted, ApiError> {
        if let Some(hosted) = self.live(id) {
            return Ok(hosted);
        }
        let stored = session_ref(id)?.id();
        let storage = self.params.storage.clone();
        if blocking(move || StoredSession::exists(stored, &storage)).await? {
            Err(ended(id))
        } else {
            Err(not_found(id))
        }
    }

    fn subscription(&self, sub: &SubscriptionId) -> Result<SessionId, ApiError> {
        self.registry
            .subscriptions()
            .get(sub)
            .cloned()
            .ok_or_else(|| not_subscribed(sub))
    }

    fn session_info(&self, id: SessionId, cwd: PathBuf) -> SessionInfo {
        SessionInfo {
            id,
            cwd,
            host: self.info.clone(),
        }
    }

    async fn fork(
        &self,
        id: &SessionId,
        at: Cursor,
    ) -> Result<(PathBuf, Resumed, SessionClaim), ApiError> {
        let hosted = self
            .live(id)
            .ok_or_else(|| rejected(RejectCode::CursorNotCuttable, NOT_OPEN_HERE))?;
        let keep = request(&hosted.requests, id, |reply| Request::Cut { at, reply }).await??;
        let source = session_ref(id)?.id();
        let storage = self.params.storage.clone();
        let cwd = hosted.cwd.clone();
        let (session, claim) =
            blocking(move || fork_stored(source, keep, &cwd, &storage)).await??;
        let resumed = Resumed::stored(SessionRef::from(claim.id()), session);
        Ok((hosted.cwd, resumed, claim))
    }

    async fn spawn(
        &self,
        cwd: PathBuf,
        resumed: Resumed,
        claim: SessionClaim,
        policy: Policy,
    ) -> Result<SessionInfo, ApiError> {
        let session = SessionId(resumed.id.to_string());
        let stored = resumed.session.as_ref();
        let title = stored.map(|stored| stored.title.clone());
        let settled = stored.map_or_else(SessionTotals::default, |stored| SessionTotals {
            usage: stored.token_usage.into(),
            ..SessionTotals::default()
        });
        let history = resumed.history.clone();
        let mut setup = self.params.factory.setup(&cwd, resumed, claim).await?;
        let project_answers = {
            let project = setup.project_config.clone();
            let cwd = cwd.clone();
            let storage = self.params.storage.clone();
            blocking(move || trust::project_answers(&project, &cwd, &storage)).await?
        };
        let (raise, raised) = unbounded_channel();
        if matches!(policy.questions, QuestionMode::Ask) {
            setup.local_tools =
                with_tool(&setup.local_tools, QUESTION_TOOL_NAME, question_tool(raise));
        }
        let opening = Opening {
            session: session.clone(),
            cwd: cwd.clone(),
            model: setup.model.spec(),
            defaults: setup.defaults,
            history,
            title,
            settled,
            project_answers,
            settings: self.params.settings.clone(),
            lua: self.params.lua.clone(),
        };
        let (runtime, events) = SessionRuntime::spawn_with(
            RuntimeParams {
                setup,
                policy,
                // The router answers for whoever attends, so the agent
                // always gets a channel to wait on.
                attendance: Attendance::Interactive,
                mode: AgentMode::Build,
                lua: self.params.lua.clone(),
            },
            self.params.factory.connector(),
        )
        .await;
        let (requests, inbox) = unbounded_channel();
        let registration = Registration {
            registry: Arc::downgrade(&self.registry),
            requests: requests.downgrade(),
        };
        // Before the driver runs, so even one that ends at once finds its
        // entry to remove.
        self.registry.sessions().insert(
            session.clone(),
            Hosted {
                cwd: cwd.clone(),
                requests,
            },
        );
        tokio::spawn(Driver::new(opening, runtime, events, raised, inbox, registration).run());
        Ok(self.session_info(session, cwd))
    }
}

#[async_trait]
impl SessionApi for LocalHost {
    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        let (cwd, resumed, claim, policy) = match req {
            OpenSession::New { cwd, policy } => {
                let claim = SessionClaim::fresh(&self.params.storage);
                let resumed = Resumed::empty(SessionRef::from(claim.id()));
                (cwd, resumed, claim, policy)
            }
            OpenSession::Resume { id, policy } => {
                // The policy of the frame it opened with holds (decision 6).
                if let Some(hosted) = self.live(&id) {
                    return Ok(self.session_info(id, hosted.cwd));
                }
                let reference = session_ref(&id)?;
                let storage = self.params.storage.clone();
                let stored = reference.id();
                let (session, claim) =
                    blocking(move || StoredSession::claim_and_load(stored, &storage))
                        .await?
                        .map_err(|e| storage_error(&id, &e))?;
                let cwd = PathBuf::from(&session.cwd);
                (cwd, Resumed::stored(reference, session), claim, policy)
            }
            OpenSession::Fork { id, at, policy } => {
                let (cwd, resumed, claim) = self.fork(&id, at).await?;
                (cwd, resumed, claim, policy)
            }
            OpenSession::Unknown(raw) => return Err(unknown(None, &raw)),
        };
        self.spawn(cwd, resumed, claim, policy).await
    }

    async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
        let live: Vec<(SessionId, Hosted)> = self
            .registry
            .sessions()
            .iter()
            .filter(|(_, hosted)| hosted.live())
            .map(|(id, hosted)| (id.clone(), hosted.clone()))
            .collect();
        let mut summaries = Vec::new();
        for (id, hosted) in &live {
            if filter.cwd.as_ref().is_some_and(|cwd| *cwd != hosted.cwd) {
                continue;
            }
            let Ok(summary) =
                request(&hosted.requests, id, |reply| Request::Summary { reply }).await
            else {
                continue;
            };
            summaries.push(SessionSummary {
                id: id.clone(),
                cwd: hosted.cwd.clone(),
                title: summary.title,
                updated_at: None,
                state: Some(summary.state),
                needs_input: summary.needs_input,
            });
        }
        if filter.live_only {
            return Ok(summaries);
        }
        let storage = self.params.storage.clone();
        let cwd = filter.cwd.map(|cwd| cwd.to_string_lossy().into_owned());
        let stored = blocking(move || match cwd {
            Some(cwd) => StoredSession::list(&cwd, &storage),
            None => StoredSession::list_all(&storage),
        })
        .await?
        .map_err(|e| internal(&e))?;
        summaries.extend(
            stored
                .into_iter()
                .map(|stored| SessionSummary {
                    id: SessionId(stored.id.to_string()),
                    cwd: PathBuf::from(stored.cwd),
                    title: Some(stored.title),
                    updated_at: Some(stored.updated_at.saturating_mul(MS_PER_SECOND)),
                    state: None,
                    needs_input: false,
                })
                .filter(|summary| live.iter().all(|(id, _)| *id != summary.id)),
        );
        Ok(summaries)
    }

    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        let session = self.subscription(sub)?;
        let hosted = self.hosted(&session).await?;
        request(&hosted.requests, &session, |reply| Request::Command {
            by: sub.clone(),
            key,
            command: cmd,
            reply,
        })
        .await?
    }

    /// The driver registers the subscription it hands out.
    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        let SubscribeRequest {
            session,
            subscriber,
            resume,
            rebind,
        } = req;
        let hosted = self.hosted(&session).await?;
        request(&hosted.requests, &session, |reply| Request::Subscribe {
            subscriber,
            resume,
            rebind,
            reply,
        })
        .await
    }

    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
        let session = self.subscription(sub)?;
        let Some(hosted) = self.live(&session) else {
            return Ok(());
        };
        let detached = request(&hosted.requests, &session, |reply| Request::Detach {
            subscription: sub.clone(),
            reply,
        })
        .await;
        // A session that ended took its subscription with it.
        detached.unwrap_or(Ok(()))
    }

    /// The driver leaves the registry before it answers, so opening the
    /// session again right after opens it anew.
    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
        let hosted = self.hosted(&id).await?;
        request(&hosted.requests, &id, |reply| Request::Close {
            plugins: SessionEndReason::Delete,
            reason: EndReason::Closed,
            reply,
        })
        .await
    }

    async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
        let live = self.live(&id);
        if let Some(hosted) = &live {
            request(&hosted.requests, &id, |reply| Request::Close {
                plugins: SessionEndReason::Delete,
                reason: EndReason::Deleted,
                reply,
            })
            .await?;
        }
        let reference = session_ref(&id)?;
        let storage = self.params.storage.clone();
        let deleted = blocking(move || {
            let claim = SessionClaim::acquire(reference.id(), &storage)?;
            StoredSession::delete(&claim, &storage)
        })
        .await?;
        match deleted {
            Ok(()) => Ok(()),
            // A session closed before its first turn was never written.
            Err(e) if live.is_some() && e.is_not_found() => Ok(()),
            Err(e) => Err(storage_error(&id, &e)),
        }
    }
}

async fn request<T>(
    requests: &UnboundedSender<Request>,
    session: &SessionId,
    make: impl FnOnce(oneshot::Sender<T>) -> Request,
) -> Result<T, ApiError> {
    let (reply, answer) = oneshot::channel();
    requests.send(make(reply)).map_err(|_| ended(session))?;
    answer.await.map_err(|_| ended(session))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    task::spawn_blocking(work).await.map_err(|e| internal(&e))
}

fn fork_stored(
    source: MakiId,
    keep: usize,
    cwd: &Path,
    storage: &StateDir,
) -> Result<(StoredSession, SessionClaim), ApiError> {
    let session = StoredSession::read_only(source, storage).map_err(|e| internal(&e))?;
    if session.messages().len() < keep {
        return Err(rejected(RejectCode::CursorNotCuttable, NOT_SAVED_YET));
    }
    let claim = SessionClaim::fresh(storage);
    let mut fork = session
        .fork(claim.id(), &cwd.to_string_lossy(), storage)
        .map_err(|e| internal(&e))?;
    fork.truncate_messages(keep);
    fork.save(&claim, storage).map_err(|e| internal(&e))?;
    Ok((fork, claim))
}

fn with_tool(tools: &LocalTools, name: &str, tool: LocalTool) -> LocalTools {
    let mut tools = HashMap::clone(tools);
    tools.insert(name.to_owned(), tool);
    Arc::new(tools)
}

/// Host ids are `MakiId`s, never reused even across restarts.
fn mint() -> String {
    MakiId::generate().to_string()
}

fn session_ref(id: &SessionId) -> Result<SessionRef, ApiError> {
    id.0.parse().map_err(|_| not_found(id))
}

fn storage_error(session: &SessionId, error: &SessionError) -> ApiError {
    if error.is_not_found() {
        not_found(session)
    } else if error.is_busy() {
        ApiError::AlreadyOpen {
            session: session.clone(),
        }
    } else {
        internal(error)
    }
}

fn internal(error: &impl ToString) -> ApiError {
    ApiError::Internal {
        message: error.to_string(),
    }
}

fn not_found(session: &SessionId) -> ApiError {
    ApiError::NotFound {
        session: session.clone(),
    }
}

fn ended(session: &SessionId) -> ApiError {
    ApiError::Ended {
        session: session.clone(),
    }
}

fn not_subscribed(subscription: &SubscriptionId) -> ApiError {
    ApiError::NotSubscribed {
        subscription: subscription.clone(),
    }
}

fn rejected(code: RejectCode, message: &str) -> ApiError {
    ApiError::Rejected {
        code,
        message: message.into(),
    }
}

fn unsupported(feature: &str) -> ApiError {
    ApiError::Unsupported {
        feature: feature.into(),
    }
}

fn unknown(parent: Option<&str>, raw: &Value) -> ApiError {
    unsupported(&feature::unknown(parent, raw))
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use maki_protocol::{
        AskAnswer, AskId, AskKinds, BackgroundMode, ClientInfo, ExcludedTools, PermissionAnswer,
        PromptInput, SessionEvent, UiSupport,
    };
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time;

    use super::*;
    use crate::testing::{Case, ScriptedProvider, Turn, guarded_call, local_host};

    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const THIRD: &str = "k-3";
    const CLIENT: &str = "host-tests";
    const REPLY: &str = "done";
    const GUARDED_CALL: &str = "toolu_guarded";
    const NOT_ASKED: &str = "the run asks before it ends";
    const GRACE_MARGIN: Duration = Duration::from_secs(1);

    fn host(provider: ScriptedProvider, state: &TempDir, settings: HostSettings) -> LocalHost {
        local_host(
            provider,
            StateDir::from_path(state.path().to_path_buf()),
            settings,
        )
    }

    fn scripted_host(script: Vec<Turn>, state: &TempDir) -> LocalHost {
        host(
            ScriptedProvider::new(script),
            state,
            HostSettings::default(),
        )
    }

    #[test_case(Case::PromptRunEndsWithTotals ; "prompt_run_ends_with_totals")]
    #[test_case(Case::KeyActsOnce ; "key_acts_once")]
    #[test_case(Case::CancelQueuedItemThenRun ; "cancel_queued_item_then_run")]
    #[test_case(Case::PermissionIsForwarded ; "permission_is_forwarded")]
    #[test_case(Case::AutoAllowPersistsNothing ; "auto_allow_persists_nothing")]
    #[test_case(Case::SubagentAskCarriesOrigin ; "subagent_ask_carries_origin")]
    #[test_case(Case::NestedAskWithoutChannelIsDenied ; "nested_ask_without_channel_is_denied")]
    #[test_case(Case::EndInputDrainsTheQueue ; "end_input_drains_the_queue")]
    #[test_case(Case::DetachIsFinal ; "detach_is_final")]
    #[test_case(Case::UnknownCommandIsUnsupported ; "unknown_command_is_unsupported")]
    #[test_case(Case::SeveralSubscribersShareOneLog ; "several_subscribers_share_one_log")]
    #[test_case(Case::AnswerRaceFirstWins ; "answer_race_first_wins")]
    #[test_case(Case::AutoAllowAnswersOnlyItsOwnRuns ; "auto_allow_answers_only_its_own_runs")]
    #[test_case(Case::UnattendedAskWaits ; "unattended_ask_waits")]
    #[test_case(Case::UnrenderedAskWaits ; "unrendered_ask_waits")]
    #[test_case(Case::UnattendedAskDeniedAfter ; "unattended_ask_denied_after")]
    #[test_case(Case::DroppedStreamRebinds ; "dropped_stream_rebinds")]
    #[test_case(Case::ResumeFromEverySeq ; "resume_from_every_seq")]
    #[test_case(Case::SlowSubscriberResumes ; "slow_subscriber_resumes")]
    #[tokio::test(start_paused = true)]
    async fn the_api_suite_passes_on_a_local_host(case: Case) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = host(
            ScriptedProvider::new(case.script()),
            &state,
            case.settings(),
        );
        case.run(&host, cwd.path()).await;
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Blocking,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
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
        subscriber(
            Attendance::Interactive,
            AskKinds {
                permission: true,
                ..AskKinds::default()
            },
        )
    }

    async fn attach(host: &LocalHost, session: &SessionId, subscriber: Subscriber) -> Subscription {
        host.subscribe(SubscribeRequest {
            session: session.clone(),
            subscriber,
            resume: None,
            rebind: None,
        })
        .await
        .unwrap()
    }

    async fn subscribed(host: &LocalHost, cwd: &TempDir) -> (SessionId, Subscription) {
        let info = host
            .open(OpenSession::New {
                cwd: cwd.path().to_path_buf(),
                policy: policy(),
            })
            .await
            .unwrap();
        let subscription = attach(host, &info.id, interactive()).await;
        (info.id, subscription)
    }

    async fn send(host: &LocalHost, subscription: &Subscription, key: &str, command: Command) {
        host.send(&subscription.id, CommandKey(key.into()), command)
            .await
            .unwrap();
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            },
        }
    }

    fn guarded_then_reply() -> Vec<Turn> {
        vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)]
    }

    /// The id of the next ask, before the run ends.
    async fn next_ask(subscription: &mut Subscription) -> AskId {
        while let Some(event) = subscription.events.next().await {
            match event.event {
                SessionEvent::Ask { id, .. } => return id,
                SessionEvent::RunEnded { .. } if event.origin.is_none() => break,
                _ => {}
            }
        }
        panic!("{NOT_ASKED}");
    }

    async fn next_run_end(subscription: &mut Subscription) {
        while let Some(event) = subscription.events.next().await {
            if matches!(event.event, SessionEvent::RunEnded { .. }) && event.origin.is_none() {
                return;
            }
        }
    }

    fn live() -> ListFilter {
        ListFilter {
            cwd: None,
            live_only: true,
        }
    }

    #[tokio::test]
    async fn a_session_that_ended_on_its_own_leaves_the_host() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (_, mut subscription) = subscribed(&host, &cwd).await;

        send(&host, &subscription, FIRST, Command::EndInput).await;
        while subscription.events.next().await.is_some() {}

        assert!(host.registry.sessions().is_empty());
        assert!(host.registry.subscriptions().is_empty());
    }

    /// A dropped stream keeps its subscription, and the ask it attends,
    /// for the grace period. Then the subscription leaves, the session
    /// stays, and the ask waits for someone else.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_stream_hands_its_ask_on_after_its_grace() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(guarded_then_reply(), &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        next_ask(&mut subscription).await;
        let dropped = subscription.id.clone();
        drop(subscription);

        assert!(!host.list(live()).await.unwrap()[0].needs_input);
        assert!(host.registry.subscriptions().contains_key(&dropped));

        time::sleep(DEFAULT_REBIND_GRACE + GRACE_MARGIN).await;

        assert!(host.list(live()).await.unwrap()[0].needs_input);
        assert!(host.registry.subscriptions().is_empty());
        assert_eq!(host.detach(&dropped).await, Err(not_subscribed(&dropped)));
        host.close(session).await.unwrap();
    }

    /// A caller that gave up before the reply leaves no client behind to
    /// attend asks for a grace period.
    #[tokio::test(start_paused = true)]
    async fn a_subscribe_nobody_waits_for_leaves_no_client() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (session, watching) = subscribed(&host, &cwd).await;
        let hosted = host.live(&session).unwrap();
        let (reply, abandoned) = oneshot::channel();
        drop(abandoned);

        let subscribe = Request::Subscribe {
            subscriber: interactive(),
            resume: None,
            rebind: None,
            reply,
        };
        hosted.requests.send(subscribe).unwrap();
        request(&hosted.requests, &session, |reply| Request::Summary {
            reply,
        })
        .await
        .unwrap();

        let registered: Vec<SubscriptionId> =
            host.registry.subscriptions().keys().cloned().collect();
        assert_eq!(registered, [watching.id.clone()]);
        host.close(session).await.unwrap();
    }

    /// A client that renders more, answers otherwise and draws floats
    /// attaches mid-run. The tool set and every earlier message stay as
    /// they were, so the prompt cache holds (decision 6).
    #[tokio::test(start_paused = true)]
    async fn attaching_another_client_keeps_requests_append_only() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let mut script = guarded_then_reply();
        script.push(Turn::Text(REPLY));
        let provider = ScriptedProvider::new(script);
        let host = host(provider.clone(), &state, HostSettings::default());
        let (session, mut first) = subscribed(&host, &cwd).await;
        send(&host, &first, FIRST, prompt()).await;
        let ask = next_ask(&mut first).await;

        let richer = Subscriber {
            attendance: Attendance::AutoAllow,
            asks: AskKinds {
                permission: true,
                question: true,
                auth: true,
                trust: true,
                plugin: true,
            },
            ui: UiSupport { floats: true },
            ..interactive()
        };
        let second = attach(&host, &session, richer).await;
        let allow = Command::Answer {
            ask,
            answer: AskAnswer::Permission {
                answer: PermissionAnswer::AllowOnce,
            },
        };
        send(&host, &first, SECOND, allow).await;
        next_run_end(&mut first).await;
        send(&host, &second, THIRD, prompt()).await;
        next_run_end(&mut first).await;

        assert_eq!(provider.requests(), 3);
        provider.assert_append_only();
        host.close(session).await.unwrap();
    }

    /// The prompt makes the session write itself to storage.
    #[tokio::test]
    async fn close_tells_a_session_that_ended_from_one_that_never_was() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(vec![Turn::Text(REPLY)], &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        send(&host, &subscription, SECOND, Command::EndInput).await;
        while subscription.events.next().await.is_some() {}

        assert_eq!(host.close(session.clone()).await, Err(ended(&session)));
        let never = SessionId(mint());
        assert_eq!(host.close(never.clone()).await, Err(not_found(&never)));
    }
}
