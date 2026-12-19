//! The session a headless run drives: one session of a host, the process's
//! own `LocalHost` built from the startup stack or one in another process,
//! and the subscription it is driven through.

use std::path::Path;
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::Context;
use futures::StreamExt;
use maki_agent::CancelToken;
use maki_config::UnattendedAsks;
use maki_protocol::{
    ApiError, AskKinds, Attendance, ClientInfo, ClientKind, Command, CommandAck, CommandKey,
    EventStream, ExcludedTools, Policy, QuestionMode, Sequenced, SessionApi, SessionEvent,
    SessionId, SessionTotals, SessionView, StartConfig, SubscribeRequest, Subscriber,
    SubscriptionId, UiSupport,
};
use maki_server::services::mcp::McpStartup;
use maki_server::{HostParams, HostSettings, LocalHost, LuaHost, background_after_input};
use maki_storage::id::MakiId;

use super::{add, since};
use crate::bootstrap::Bootstrap;
use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::resume::{self, Opened};
use crate::setup;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const OPEN_FAILED: &str = "open the session";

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
    /// The host the session runs on, which a `--remote` run reaches in
    /// another process.
    host: Arc<dyn SessionApi>,
    id: SessionId,
    subscription: SubscriptionId,
    feed: Feed,
}

impl HeadlessSession {
    /// Opens the session the run's flags name on a host of this process,
    /// built from the startup stack.
    pub async fn open_local(boot: &Bootstrap, frontend: Frontend) -> Result<Self> {
        let host = local_host(boot, frontend.unattended_asks);
        Self::open(host, &boot.launch.cli, &boot.launch.cwd, frontend).await
    }

    /// Opens the session `cli` names on `host` and subscribes to it, caught
    /// up. `host` claims, reads and forks it, wherever it runs.
    pub async fn open(
        host: Arc<dyn SessionApi>,
        cli: &Cli,
        cwd: &Path,
        frontend: Frontend,
    ) -> Result<Self> {
        let policy = Policy {
            background: background_after_input(cli.background_wait()),
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        };
        let Opened { info, start_type } = resume::open(&*host, cli, cwd, policy, frontend.config)
            .await
            .context(OPEN_FAILED)?;
        setup::report_session_start(start_type, Some(&info.id));
        let client = ClientInfo {
            name: frontend.name.into(),
            version: VERSION.into(),
            kind: frontend.kind,
        };
        let subscription = host
            .subscribe(SubscribeRequest {
                session: info.id.clone(),
                subscriber: subscriber(frontend.attendance, true, client),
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
            feed,
        })
    }

    pub fn id(&self) -> &SessionId {
        &self.id
    }

    pub fn view(&self) -> &SessionView {
        &self.feed.view
    }

    pub async fn send(&mut self, command: Command) -> Result<CommandAck, ApiError> {
        // Never reused, not even by a later process resuming the session:
        // the host knows a prompt by its key after a reopen too.
        let key = CommandKey(MakiId::generate().to_string());
        self.host.send(&self.subscription, key, command).await
    }

    /// Attends asks anew on the same subscription, with no catch-up to
    /// fold again. `answers` is whether anyone still reads the asks it is
    /// sent.
    pub async fn attend(&mut self, attendance: Attendance, answers: bool) -> Result<(), ApiError> {
        let asks = asks(&attendance, answers);
        self.send(Command::Attend { attendance, asks })
            .await
            .map(drop)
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

/// The process's own host for a headless run, which ends its sessions
/// when the run lets it go.
fn local_host(boot: &Bootstrap, unattended_asks: UnattendedAsks) -> Arc<dyn SessionApi> {
    let (launch, stack) = (&boot.launch, &boot.stack);
    let factory = stack.session_factory(launch, McpStartup::Ready, stop_token(boot));
    Arc::new(LocalHost::new(HostParams {
        lua: Some(LuaHost::sole(stack.plugin_host.event_handle())),
        settings: HostSettings {
            unattended_asks,
            custom_commands: !launch.cli.no_commands,
            ..HostSettings::default()
        },
        ..HostParams::new(Arc::new(factory), launch.storage.clone())
    }))
}

/// `-p` and the SDK offer no `question` tool and settle login and trust
/// before the session starts, so a permission is the one ask they take, and
/// only while someone reads them. Advertising none otherwise leaves a wake's
/// ask to `unattended_asks`, never parked on a client that cannot answer.
fn subscriber(attendance: Attendance, answers: bool, client: ClientInfo) -> Subscriber {
    Subscriber {
        asks: asks(&attendance, answers),
        attendance,
        ui: UiSupport::default(),
        client,
    }
}

fn asks(attendance: &Attendance, answers: bool) -> AskKinds {
    AskKinds {
        permission: answers && *attendance != Attendance::Unattended,
        ..AskKinds::default()
    }
}

/// A subscription's events, its catch-up folded silently: what it restates
/// already went out.
struct Feed {
    view: SessionView,
    events: EventStream,
    /// The spend the session had before this process opened it.
    carried: SessionTotals,
}

impl Feed {
    fn new(events: EventStream) -> Self {
        Self {
            view: SessionView::default(),
            events,
            carried: SessionTotals::default(),
        }
    }

    async fn catch_up(&mut self) {
        while let Some(event) = self.events.next().await {
            let caught_up = matches!(event.event, SessionEvent::ReplayComplete);
            self.fold(&event);
            if caught_up {
                return;
            }
        }
    }

    /// Cancel safe: state changes only once an event arrived.
    async fn next(&mut self) -> Option<Sequenced> {
        let event = self.events.next().await?;
        self.fold(&event);
        Some(event)
    }

    fn fold(&mut self, event: &Sequenced) {
        carry(&mut self.carried, &self.view, event);
        self.view.apply(event);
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
    use futures::stream;
    use maki_protocol::Seq;

    use super::*;

    const TITLE: &str = "from the catch-up";
    const LIVE_DRAFT: &str = "typed after the catch-up";

    fn root(event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event,
        }
    }

    #[tokio::test]
    async fn the_catch_up_is_folded_and_only_live_events_come_next() {
        let live = root(SessionEvent::Draft {
            text: LIVE_DRAFT.into(),
        });
        let events = stream::iter([
            root(SessionEvent::Title {
                title: TITLE.into(),
            }),
            root(SessionEvent::ReplayComplete),
            live.clone(),
        ]);
        let mut feed = Feed::new(Box::pin(events));

        feed.catch_up().await;
        assert_eq!(feed.view.title.as_deref(), Some(TITLE));

        assert_eq!(feed.next().await, Some(live));
        assert_eq!(feed.view.draft, LIVE_DRAFT);
        assert_eq!(feed.next().await, None);
    }
}
