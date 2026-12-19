//! The session a headless run drives: one `LocalHost` session built from the
//! startup stack, and the subscription it is driven through.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use color_eyre::Result;
use color_eyre::eyre::{Context, Report, eyre};
use futures::StreamExt;
use maki_agent::headless::SessionSetup;
use maki_agent::mcp::{self, McpHandle};
use maki_agent::permissions::PluginRuleStore;
use maki_agent::tools::ToolRegistry;
use maki_agent::{AgentConfig, CancelToken, HostPrompt, PermissionsConfig, SessionDefaults};
use maki_config::{ModelPolicy, ProjectConfig, UnattendedAsks};
use maki_lua::EventHandle;
use maki_protocol::{
    ApiError, AskKinds, Attendance, ClientInfo, ClientKind, Command, CommandAck, CommandKey,
    EventStream, ExcludedTools, McpServerConfig, OpenSession, Policy, QuestionMode, RejectCode,
    Sequenced, SessionApi, SessionEvent, SessionId, SessionTotals, SessionView, StartConfig,
    SubscribeRequest, Subscriber, SubscriptionId, UiSupport,
};
use maki_providers::Timeouts;
use maki_providers::model::Model;
use maki_server::services::mcp::injected;
use maki_server::{
    HostParams, HostSettings, LocalHost, LuaHost, SessionFactory, SetupRequest,
    background_after_input,
};

use super::{add, since};
use crate::bootstrap::Bootstrap;
use crate::interrupt::Interrupt;
use crate::resume::Resolved;
use crate::setup;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MCP_CONFIG_ERROR: &str = "MCP config error";
const OPEN_FAILED: &str = "open the session";
/// `resume::resolve` checked the id, so only a race with another process
/// gets here.
const SESSION_ID_TAKEN: &str = "--session-id names a session that already exists";

/// Every session on the stack this process started with. The host owns ids,
/// claims and transcripts, and hands them through.
struct StackFactory {
    model: Model,
    config: AgentConfig,
    permissions: PermissionsConfig,
    timeouts: Timeouts,
    lua: EventHandle,
    defaults: SessionDefaults,
    model_policy: Arc<ModelPolicy>,
    plugin_rules: Arc<PluginRuleStore>,
    project_config: ProjectConfig,
    host_prompt: HostPrompt,
    stop: CancelToken,
}

#[async_trait]
impl SessionFactory for StackFactory {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
        let SetupRequest {
            cwd,
            resumed,
            claim,
            mcp_servers,
        } = request;
        // Per session, not per process: plugin callbacks see the id they build for.
        let prompt_slots = self
            .lua
            .collect_prompt_slots(Some(resumed.id.as_str()))
            .await;
        Ok(SessionSetup {
            model: self.model.clone(),
            registry: Arc::clone(ToolRegistry::global_arc()),
            config: self.config.clone(),
            permissions_config: self.permissions.clone(),
            timeouts: self.timeouts,
            prompt_slots: Arc::new(prompt_slots),
            mcp_handle: connect_mcp(&cwd, &self.project_config, &mcp_servers).await,
            initial_wd: cwd,
            resumed,
            claim,
            yolo: false,
            host_prompt: self.host_prompt.clone(),
            defaults: self.defaults,
            model_policy: Arc::clone(&self.model_policy),
            plugin_rules: Arc::clone(&self.plugin_rules),
            project_config: self.project_config.clone(),
            local_tools: Default::default(),
            stop: self.stop.clone(),
        })
    }

    fn model_policy(&self) -> Arc<ModelPolicy> {
        Arc::clone(&self.model_policy)
    }
}

/// Connected before the session starts, so its first turn and the init
/// message see every tool. Nothing shows a headless run's config errors but
/// stderr.
async fn connect_mcp(
    cwd: &Path,
    project_config: &ProjectConfig,
    servers: &[McpServerConfig],
) -> Option<McpHandle> {
    let (handle, errors) =
        mcp::start_with_extra(cwd, project_config.clone(), injected(servers)).await;
    if !errors.is_empty() {
        eprintln!("{MCP_CONFIG_ERROR}: {errors}");
    }
    if let Some(handle) = &handle {
        handle.ready().await;
    }
    handle
}

/// Who drives a headless session, and what it starts with.
pub struct Frontend {
    pub name: &'static str,
    pub kind: ClientKind,
    pub attendance: Attendance,
    pub config: StartConfig,
    /// What an ask nobody attends does.
    pub unattended_asks: UnattendedAsks,
}

pub struct HeadlessSession {
    host: LocalHost,
    id: SessionId,
    subscription: SubscriptionId,
    client: ClientInfo,
    feed: Feed,
    keys: u64,
}

impl HeadlessSession {
    /// Opens the session `resolved` names, here, and subscribes to it,
    /// caught up.
    pub async fn open(boot: &Bootstrap, resolved: Resolved, frontend: Frontend) -> Result<Self> {
        let (launch, stack) = (&boot.launch, &boot.stack);
        let lua = stack.plugin_host.event_handle();
        let factory = StackFactory {
            model: stack.model.clone(),
            config: stack.config.agent.clone(),
            permissions: stack.config.permissions.clone(),
            timeouts: stack.timeouts(),
            lua: lua.clone(),
            defaults: stack.config.session_defaults,
            model_policy: Arc::new(stack.config.provider.model_policy.clone()),
            plugin_rules: stack.plugin_host.plugin_rules(),
            project_config: boot.trust.project_config.clone(),
            host_prompt: launch.cli.host_prompt(),
            stop: stop_token(boot),
        };
        let host = LocalHost::new(HostParams {
            lua: Some(LuaHost::sole(lua)),
            settings: HostSettings {
                unattended_asks: frontend.unattended_asks,
                custom_commands: !launch.cli.no_commands,
                ..HostSettings::default()
            },
            ..HostParams::new(Arc::new(factory), launch.storage.clone())
        });
        let policy = Policy {
            background: background_after_input(launch.cli.background_wait()),
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        };
        let start_type = resolved.start_type;
        // The host claims and reads the session itself, so this run's claim
        // goes before the open. A fork was already written under its new id.
        let (resumed, claim) = resolved.into_resumed();
        let id = SessionId(resumed.id.to_string());
        let stored = resumed.session.is_some();
        drop((resumed, claim));
        let (config, cwd) = (frontend.config, launch.cwd.clone());
        // Every id is concrete by now, so a new session runs under the one
        // `resolved` reported. A stored one runs here, wherever it ran last.
        let request = if stored {
            OpenSession::Resume {
                id: id.clone(),
                cwd: Some(cwd),
                policy,
                config,
                mcp_servers: Vec::new(),
            }
        } else {
            OpenSession::New {
                id: Some(id.clone()),
                cwd,
                policy,
                config,
                mcp_servers: Vec::new(),
            }
        };
        let info = host.open(request).await.map_err(|e| open_error(e, &id))?;
        setup::report_session_start(start_type, Some(&info.id));
        let client = ClientInfo {
            name: frontend.name.into(),
            version: VERSION.into(),
            kind: frontend.kind,
        };
        let subscription = host
            .subscribe(SubscribeRequest {
                session: info.id.clone(),
                subscriber: subscriber(frontend.attendance, true, &client),
                resume: None,
                rebind: None,
            })
            .await
            .context("subscribe to the session")?;
        let mut feed = Feed::new(subscription.events);
        feed.catch_up().await;
        Ok(Self {
            host,
            id: info.id,
            subscription: subscription.id,
            client,
            feed,
            keys: 0,
        })
    }

    pub fn id(&self) -> &SessionId {
        &self.id
    }

    pub fn view(&self) -> &SessionView {
        &self.feed.view
    }

    pub async fn send(&mut self, command: Command) -> Result<CommandAck, ApiError> {
        self.keys += 1;
        let key = CommandKey(self.keys.to_string());
        self.host.send(&self.subscription, key, command).await
    }

    /// Takes the subscription over under a new attendance. `answers` is
    /// whether anyone still reads the asks it is sent.
    pub async fn attend(&mut self, attendance: Attendance, answers: bool) -> Result<(), ApiError> {
        let subscription = self
            .host
            .subscribe(SubscribeRequest {
                session: self.id.clone(),
                subscriber: subscriber(attendance, answers, &self.client),
                resume: None,
                rebind: Some(self.subscription.clone()),
            })
            .await?;
        self.subscription = subscription.id;
        self.feed.handed.push_back(subscription.events);
        Ok(())
    }

    /// The next live event, folded into [`Self::view`]. `None` once the
    /// session ended. Cancel safe.
    pub async fn next(&mut self) -> Option<Sequenced> {
        self.feed.next().await
    }

    /// What this process spent of the session's final `totals`.
    pub fn spent(&self, totals: &SessionTotals) -> SessionTotals {
        since(totals, &self.feed.carried)
    }
}

/// Fires on the first SIGINT or SIGTERM.
pub fn stop_token(boot: &Bootstrap) -> CancelToken {
    boot.interrupt
        .as_ref()
        .map_or_else(CancelToken::none, Interrupt::stop)
}

fn open_error(error: ApiError, id: &SessionId) -> Report {
    let report = match error {
        ApiError::Rejected {
            code: RejectCode::SessionExists,
            ..
        } => eyre!("{SESSION_ID_TAKEN}: {id}"),
        // The message names the value, which the user passed.
        ApiError::Rejected {
            code: RejectCode::InvalidValue | RejectCode::UnknownModel,
            message,
        } => eyre!(message),
        error => Report::new(error),
    };
    report.wrap_err(OPEN_FAILED)
}

/// `-p` and the SDK offer no `question` tool and settle login and trust
/// before the session starts, so a permission is the one ask they take, and
/// only while someone reads them. Advertising none otherwise leaves a wake's
/// ask to `unattended_asks`, never parked on a client that cannot answer.
fn subscriber(attendance: Attendance, answers: bool, client: &ClientInfo) -> Subscriber {
    let permission = answers && attendance != Attendance::Unattended;
    Subscriber {
        attendance,
        asks: AskKinds {
            permission,
            ..AskKinds::default()
        },
        ui: UiSupport::default(),
        client: client.clone(),
    }
}

/// A subscription's events, each catch-up folded silently: what it restates
/// already went out.
struct Feed {
    view: SessionView,
    /// The catch-up being folded, from scratch since it restates the whole
    /// session. It replaces `view` at its `ReplayComplete`, so a read between
    /// two of its events still sees the last whole view.
    pending: Option<SessionView>,
    events: EventStream,
    /// The streams rebinds handed over, oldest first. Each one starts where
    /// the one before it ends, so none is read before its predecessor ran
    /// dry.
    handed: VecDeque<EventStream>,
    /// Read from a stream a rebind handed over.
    rebound: bool,
    /// The spend the session had before this process opened it.
    carried: SessionTotals,
}

impl Feed {
    fn new(events: EventStream) -> Self {
        Self {
            view: SessionView::default(),
            pending: Some(SessionView::default()),
            events,
            handed: VecDeque::new(),
            rebound: false,
            carried: SessionTotals::default(),
        }
    }

    async fn catch_up(&mut self) {
        while self.pending.is_some()
            && let Some(event) = self.events.next().await
        {
            self.fold(event);
        }
    }

    /// Cancel safe: state changes only once an event arrived, and a dropped
    /// call leaves the catch-up in `pending` for the next one to finish.
    async fn next(&mut self) -> Option<Sequenced> {
        loop {
            match self.events.next().await {
                Some(event) => {
                    if let Some(live) = self.fold(event) {
                        return Some(live);
                    }
                }
                None => {
                    self.events = self.handed.pop_front()?;
                    self.pending = Some(SessionView::default());
                    self.rebound = true;
                }
            }
        }
    }

    /// Hands `event` back when it is live, not part of a catch-up.
    fn fold(&mut self, event: Sequenced) -> Option<Sequenced> {
        let Some(pending) = &mut self.pending else {
            carry(&mut self.carried, &self.view, &event);
            self.view.apply(&event);
            return Some(event);
        };
        // A rebind's catch-up restates spend this feed already counted.
        if !self.rebound {
            carry(&mut self.carried, pending, &event);
        }
        pending.apply(&event);
        if matches!(event.event, SessionEvent::ReplayComplete)
            && let Some(caught_up) = self.pending.take()
        {
            self.view = caught_up;
        }
        None
    }
}

/// A root `Usage` that spent nothing restates spend from before this
/// process: the stored session's, or its price once the host knows it.
fn carry(carried: &mut SessionTotals, view: &SessionView, event: &Sequenced) {
    if let (None, SessionEvent::Usage { turn, totals, .. }) = (&event.origin, &event.event)
        && *turn == SessionTotals::default()
    {
        add(carried, &since(totals, &view.root.totals));
    }
}

#[cfg(test)]
mod tests {
    use futures::channel::mpsc;
    use futures::{FutureExt, stream};
    use maki_protocol::Seq;

    use super::*;

    const OLD_TITLE: &str = "before the rebind";
    const NEW_TITLE: &str = "after the rebind";
    const LIVE_DRAFT: &str = "typed after the catch-up";

    fn root(event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event,
        }
    }

    fn title(title: &str) -> Sequenced {
        root(SessionEvent::Title {
            title: title.into(),
        })
    }

    #[tokio::test]
    async fn dropped_next_mid_catch_up_keeps_the_old_view() {
        let first = stream::iter([title(OLD_TITLE), root(SessionEvent::ReplayComplete)]);
        let mut feed = Feed::new(Box::pin(first));
        feed.catch_up().await;
        let (rebound, events) = mpsc::unbounded();
        feed.handed.push_back(Box::pin(events));
        rebound.unbounded_send(title(NEW_TITLE)).unwrap();

        assert_eq!(feed.next().now_or_never(), None);
        assert_eq!(feed.view.title.as_deref(), Some(OLD_TITLE));

        let live = root(SessionEvent::Draft {
            text: LIVE_DRAFT.into(),
        });
        rebound
            .unbounded_send(root(SessionEvent::ReplayComplete))
            .unwrap();
        rebound.unbounded_send(live.clone()).unwrap();
        assert_eq!(feed.next().await, Some(live));
        assert_eq!(feed.view.title.as_deref(), Some(NEW_TITLE));
        assert_eq!(feed.view.draft, LIVE_DRAFT);
    }
}
