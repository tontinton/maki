//! The session a headless run drives: one session of a host, the process's
//! own `LocalHost` built from the startup stack or a `maki serve` that
//! `--remote` reaches, and the subscription it is driven through.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail, eyre};
use futures::StreamExt;
use maki_agent::CancelToken;
use maki_config::UnattendedAsks;
use maki_otel::emit::START_FRESH;
use maki_protocol::{
    ApiError, Ask, AskKinds, Attendance, CancelTarget, ClientInfo, ClientKind, Command, CommandAck,
    CommandKey, EventStream, ExcludedTools, HostInfo, Policy, QuestionMode, QueueItemId, Sequenced,
    SessionApi, SessionEvent, SessionId, SessionTotals, SessionView, StartConfig, SubscribeRequest,
    Subscriber, SubscriptionId, UiSupport,
};
use maki_server::services::mcp::McpStartup;
use maki_server::{HostParams, HostSettings, LocalHost, LuaHost, background_after_input};
use maki_storage::id::MakiId;
use tokio::time::timeout;
use tracing::warn;

use super::{add, since};
use crate::bootstrap::{Bootstrap, Stack, report_warnings};
use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::resume::{self, Opened};
use crate::setup;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const OPEN_FAILED: &str = "open the session";
/// A send that lost its link waits for the redial and goes again under
/// the same key, which the host acts on once (decision 15). Bounded, since a
/// host given up on fails every send at once.
const SEND_ATTEMPTS: usize = 3;
/// How long a stop waits for the host to take its cancel before this
/// process lets go of a run that may still be going there.
const REMOTE_CANCEL_WAIT: Duration = Duration::from_secs(10);
const REMOTE_CANCEL_FAILED: &str = "could not cancel the run on the remote host";
const CANCEL_TIMED_OUT: &str = "the host did not answer in time";
const RUN_MAY_GO_ON: &str = "the run may still be going on the host";
const STREAM_ENDED: &str = "the stream ended before the session did";
const RESUME_WITH: &str = "resume it with";
const UNTRUSTED_HOST_FOLDER: &str = "the host has not trusted this folder, which no `-p` or SDK run can answer: run `maki trust add` there first";
const NOT_WITHDRAWN: &str = "a prompt stays queued on the host";
const SESSION_LEFT: &str = "the session stays on the host";
/// A host that never ends the catch-up would hold the run before its
/// first event for good.
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const NOT_CAUGHT_UP: &str = "the stream ended before the session caught up";
const CATCH_UP_TIMED_OUT: &str = "the host did not catch the session up within";

/// Where a headless run's session runs.
pub enum Host<'a> {
    /// A `LocalHost` of this process, built from its startup stack.
    Local(&'a Bootstrap),
    /// A host in another process, reached by `--remote`.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only `cmd::attach` builds it, which is unix only")
    )]
    Remote(Arc<dyn SessionApi>),
}

/// What a headless mode runs with, wherever its session runs.
pub struct Headless<'a> {
    pub cli: &'a Cli,
    /// The folder the session works in, on its host.
    pub cwd: &'a Path,
    /// Fires on the first SIGINT or SIGTERM.
    pub stop: CancelToken,
    pub host: Host<'a>,
}

impl<'a> Headless<'a> {
    pub fn local(boot: &'a Bootstrap) -> Self {
        Self {
            cli: &boot.launch.cli,
            cwd: &boot.launch.cwd,
            stop: boot
                .interrupt
                .as_ref()
                .map_or_else(CancelToken::none, Interrupt::stop),
            host: Host::Local(boot),
        }
    }
}

/// Who drives a headless session, and what it starts with.
pub struct Frontend {
    pub name: &'static str,
    pub kind: ClientKind,
    pub attendance: Attendance,
    pub config: StartConfig,
    /// What an ask nobody attends does on a host of this process. `None`
    /// keeps the config's. A remote host follows its own.
    pub unattended_asks: Option<UnattendedAsks>,
}

pub struct HeadlessSession {
    /// The host the session runs on, which a `--remote` run reaches in
    /// another process.
    host: Arc<dyn SessionApi>,
    id: SessionId,
    subscription: SubscriptionId,
    feed: Feed,
    /// A remote session's work outlives this process, so the first signal
    /// cancels it there, as a stop does to a session of this process. Gone
    /// once sent.
    remote_stop: Option<CancelToken>,
    /// Whether `SessionEnded` came, else the stream was cut off.
    ended: bool,
    /// Whether this run made the session, which a fork does too.
    created: bool,
}

impl HeadlessSession {
    /// Opens the session the run's flags name on the run's host. A remote
    /// one starts with `-m` and `--yolo`, and one it resumes else goes on
    /// with its own settings. A local run always starts on the model of its
    /// startup stack, also in a session that ran on another.
    pub async fn start(run: &Headless<'_>, mut frontend: Frontend) -> Result<Self> {
        let (host, remote_stop) = match &run.host {
            Host::Local(boot) => {
                let Stack { model, config, .. } = &boot.stack;
                frontend.config.model = Some(model.spec());
                frontend.config.fast = Some(config.session_defaults.fast);
                let host = local_host(boot, frontend.unattended_asks, run.stop.clone());
                (host, None)
            }
            Host::Remote(host) => {
                frontend.config.model.clone_from(&run.cli.model);
                frontend.config.yolo = run.cli.yolo.then_some(true);
                (Arc::clone(host), Some(run.stop.clone()))
            }
        };
        let mut session = Self::open(host, run.cli, run.cwd, frontend).await?;
        session.remote_stop = remote_stop;
        Ok(session)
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
            .map_err(|e| eyre!(e.describe(&host.info())))
            .context("subscribe to the session")?;
        let mut feed = Feed::new(subscription.events);
        match timeout(CATCH_UP_TIMEOUT, feed.catch_up()).await {
            Ok(true) => {}
            Ok(false) => bail!(NOT_CAUGHT_UP),
            Err(_) => bail!("{CATCH_UP_TIMED_OUT} {}s", CATCH_UP_TIMEOUT.as_secs()),
        }
        Ok(Self {
            host,
            id: info.id,
            subscription: subscription.id,
            feed,
            remote_stop: None,
            ended: false,
            created: start_type == START_FRESH,
        })
    }

    pub fn id(&self) -> &SessionId {
        &self.id
    }

    pub fn view(&self) -> &SessionView {
        &self.feed.view
    }

    /// What the host says of itself, like the version an error names.
    pub fn host_info(&self) -> HostInfo {
        self.host.info()
    }

    pub async fn send(&mut self, command: Command) -> Result<CommandAck, ApiError> {
        // Never reused, not even by a later process resuming the session:
        // the host knows a prompt by its key after a reopen too.
        let key = CommandKey(MakiId::generate().to_string());
        let mut attempt = 1;
        loop {
            let sent = self
                .host
                .send(&self.subscription, key.clone(), command.clone())
                .await;
            match sent {
                Err(ApiError::Transport { .. }) if attempt < SEND_ATTEMPTS => attempt += 1,
                sent => return sent,
            }
        }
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
    /// session ended, the stream was cut off, or a stop could not cancel
    /// the remote run. Cancel safe: a stop whose cancel was cut short sends
    /// it again on the next call.
    pub async fn next(&mut self) -> Option<Sequenced> {
        let event = self.next_event().await?;
        self.ended |= matches!(event.event, SessionEvent::SessionEnded { .. });
        Some(event)
    }

    async fn next_event(&mut self) -> Option<Sequenced> {
        loop {
            let Some(stop) = self.remote_stop.clone() else {
                return self.feed.next().await;
            };
            tokio::select! {
                event = self.feed.next() => return event,
                () = stop.cancelled() => {
                    let cancelled = self.cancel_remote().await;
                    self.remote_stop = None;
                    if !cancelled {
                        return None;
                    }
                }
            }
        }
    }

    /// `false` when the host did not take the cancel in time, so the run
    /// may go on there after this process exits.
    async fn cancel_remote(&mut self) -> bool {
        let cancel = Command::Cancel {
            target: CancelTarget::All,
        };
        let error = match timeout(REMOTE_CANCEL_WAIT, self.send(cancel)).await {
            Ok(Ok(_)) => return true,
            Ok(Err(error)) => error.describe(&self.host.info()),
            Err(_) => CANCEL_TIMED_OUT.to_owned(),
        };
        warn!(%error, session = %self.id, "{REMOTE_CANCEL_FAILED}");
        eprintln!(
            "maki: {REMOTE_CANCEL_FAILED}: {error}, so {RUN_MAY_GO_ON} (session {})",
            self.id
        );
        false
    }

    /// Why the stream ended before the session did, `None` once it ended.
    /// A remote run may go on without this process, so the message names
    /// how to pick it up again.
    pub fn cut_off(&self, cli: &Cli) -> Option<String> {
        if self.ended {
            return None;
        }
        let id = &self.id;
        Some(match &cli.remote {
            Some(target) => format!(
                "{STREAM_ENDED} (session {id}), {RUN_MAY_GO_ON}: {RESUME_WITH} `-r {id} --remote {}`",
                target.quoted()
            ),
            None => format!("{STREAM_ENDED} (session {id})"),
        })
    }

    /// Why the run cannot go on: the host waits on its folder's trust,
    /// which holds every command until someone answers, and a headless run
    /// never can. The ask may come in the catch-up or live.
    pub fn untrusted(&self) -> Option<String> {
        self.feed
            .view
            .asks
            .iter()
            .find_map(|pending| match &pending.ask {
                Ask::Trust { path, .. } => {
                    Some(format!("{UNTRUSTED_HOST_FOLDER} ({})", path.display()))
                }
                _ => None,
            })
    }

    /// Leaves nothing on the host of a run that cannot go on. `queued` comes
    /// back out of the queue, so it never runs once this client is gone,
    /// and a later run of the same prompt never runs it twice. The session
    /// this run made is deleted, and one it resumed is closed.
    pub async fn abandon(&mut self, queued: Vec<QueueItemId>) {
        for item in queued {
            if let Err(error) = self.send(Command::QueueRemove { item }).await {
                warn!(%error, session = %self.id, "{NOT_WITHDRAWN}");
            }
        }
        let id = self.id.clone();
        let left = match self.created {
            true => self.host.delete(id).await,
            false => self.host.close(id).await.map(drop),
        };
        match left {
            Ok(()) | Err(ApiError::Ended { .. } | ApiError::NotFound { .. }) => {}
            Err(error) => warn!(%error, session = %self.id, "{SESSION_LEFT}"),
        }
    }

    /// What this process spent of the session's final `totals`.
    pub fn spent(&self, totals: &SessionTotals) -> SessionTotals {
        since(totals, &self.feed.carried)
    }
}

/// The process's own host for a headless run, which ends its sessions
/// when the run lets it go or `stop` fires.
fn local_host(
    boot: &Bootstrap,
    unattended_asks: Option<UnattendedAsks>,
    stop: CancelToken,
) -> Arc<dyn SessionApi> {
    let (launch, stack) = (&boot.launch, &boot.stack);
    let factory = stack.session_factory(launch, McpStartup::Ready, stop);
    Arc::new(LocalHost::new(HostParams {
        lua: Some(LuaHost::sole(stack.plugin_host.event_handle())),
        settings: HostSettings {
            unattended_asks: unattended_asks.unwrap_or(stack.config.unattended_asks),
            custom_commands: !launch.cli.no_commands,
            // It prints what happens from here on.
            earlier_bytes: 0,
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

    /// `false` when the stream ended first.
    async fn catch_up(&mut self) -> bool {
        while let Some(event) = self.events.next().await {
            let caught_up = matches!(event.event, SessionEvent::ReplayComplete);
            self.fold(&event);
            if caught_up {
                return true;
            }
        }
        false
    }

    /// Cancel safe: state changes only once an event arrived.
    async fn next(&mut self) -> Option<Sequenced> {
        let event = self.events.next().await?;
        if let SessionEvent::Notice { text } = &event.event
            && self.view.root.runs.is_empty()
        {
            // How the session opened, like on another model than it ran on.
            report_warnings([text.clone()]);
        }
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
pub mod testing {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use maki_config::PROJECT_DIR;
    use maki_protocol::SessionApi;
    use maki_server::testing::{ScriptedProvider, asking_trust_host};
    use maki_storage::StateDir;

    const GIT_DIR: &str = ".git";
    const INIT_FILE: &str = "init.lua";
    const GATED_INIT: &str = "return {}";

    /// A host as `maki serve` runs a worker in `folder`, which ships a gated
    /// file nobody answered for, so each session asks for its trust first.
    pub fn untrusted_host(state: &Path, folder: &Path) -> Arc<dyn SessionApi> {
        fs::create_dir(folder.join(GIT_DIR)).unwrap();
        fs::create_dir(folder.join(PROJECT_DIR)).unwrap();
        fs::write(folder.join(PROJECT_DIR).join(INIT_FILE), GATED_INIT).unwrap();
        let storage = StateDir::from_path(state.to_path_buf());
        let model = ScriptedProvider::new(Vec::new());
        Arc::new(asking_trust_host(model, storage, folder))
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use futures::stream;
    use maki_acp::testing::{Pipes, REMOTE_LATENCY};
    use maki_acp::{Dialer, RemoteHost};
    use maki_protocol::{AskAnswer, Encoder, PermissionAnswer, PromptInput, RunOutcome, Seq};
    use maki_server::testing::{Turn, guarded_call, scripted_host};
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::claude_stream::{ClaudeStream, Output, claude_tool_name};

    const TITLE: &str = "from the catch-up";
    const LIVE_DRAFT: &str = "typed after the catch-up";
    const SDK_ARGS: [&str; 4] = ["maki", "-p", "--input-format", "stream-json"];
    const CLIENT: &str = "headless-test";
    const GUARDED_CALL: &str = "toolu_guarded";
    const PROMPT: &str = "fix the build";
    const REPLY: &str = "fixed";
    const CALL: &str = "toolu_1";
    const UNKNOWN_TOOL: &str = "no_such_tool";
    const WHOLE_ANSWER: &str = "The bug is in auth.rs, line 7.";
    const FEED_CAPACITY: usize = 64;
    const NOT_CONNECTED: &str = "the remote host connects";
    const NOT_OPENED: &str = "the session opens on the remote host";
    const NOT_SENT: &str = "the command is taken";
    const ENDED_EARLY: &str = "the stream ended before the run did";
    const NOT_DONE: &str = "the run did not finish on the host";
    const REMOTE_TARGET: &str = "box";
    const REMOTE_ARGS: [&str; 4] = ["maki", "-p", "--remote", REMOTE_TARGET];
    const NOT_DETACHED: &str = "the host lets the subscription go";
    const CUT_OFF_UNTOLD: &str = "a stream cut off names how to resume, an ended one does not";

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
            writers: None,
        });
        let events = stream::iter([
            root(SessionEvent::Title {
                title: TITLE.into(),
            }),
            root(SessionEvent::ReplayComplete),
            live.clone(),
        ]);
        let mut feed = Feed::new(Box::pin(events));

        assert!(feed.catch_up().await, "{NOT_CAUGHT_UP}");
        assert_eq!(feed.view.title.as_deref(), Some(TITLE));

        assert_eq!(feed.next().await, Some(live));
        assert_eq!(feed.view.draft, LIVE_DRAFT);
        assert_eq!(feed.next().await, None);
    }

    /// The SDK with `--remote`, and the link drops while the run waits on
    /// its ask. The run goes on on the host, the answer goes once the link
    /// is back, and the stream replays what the drop held up, so the run's
    /// end reaches the client.
    #[tokio::test(start_paused = true)]
    async fn a_remote_run_outlives_a_dropped_link_and_its_stream_replays() {
        let cwd = TempDir::new().unwrap();
        let script = vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)];
        let (host, _state) = scripted_host(script, HostSettings::default());
        let pipes = Pipes::new(host, cwd.path(), REMOTE_LATENCY);
        let dialer: Arc<dyn Dialer> = pipes.clone();
        let remote = RemoteHost::connect(dialer, FEED_CAPACITY)
            .await
            .expect(NOT_CONNECTED);
        let cli = Cli::parse_from(SDK_ARGS);
        let frontend = Frontend {
            name: CLIENT,
            kind: ClientKind::Sdk,
            attendance: Attendance::Interactive,
            config: StartConfig::default(),
            unattended_asks: None,
        };
        let mut session = HeadlessSession::open(Arc::new(remote), &cli, cwd.path(), frontend)
            .await
            .expect(NOT_OPENED);
        let input = PromptInput {
            text: PROMPT.into(),
            images: Vec::new(),
        };
        session
            .send(Command::Prompt { input })
            .await
            .expect(NOT_SENT);
        let ask = loop {
            if let SessionEvent::Ask { id, .. } = session.next().await.expect(ENDED_EARLY).event {
                break id;
            }
        };

        pipes.cut();
        let answer = AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        };
        session
            .send(Command::Answer { ask, answer })
            .await
            .expect(NOT_SENT);

        let outcome = loop {
            let event = session.next().await.expect(ENDED_EARLY);
            if let (None, SessionEvent::RunEnded { outcome, .. }) = (event.origin, event.event) {
                break outcome;
            }
        };
        assert!(matches!(outcome, RunOutcome::Done { .. }), "{NOT_DONE}");
    }

    /// The agent asks for the rest of a cut answer, and again after an empty
    /// turn, so its real prompts must not pass for something new to answer.
    #[test_case(vec![Turn::Cut("The bug is in "), Turn::Cut("auth.rs, "), Turn::Text("line 7.")] ; "cut_twice")]
    #[test_case(vec![Turn::Cut("The bug is in "), Turn::Text(""), Turn::Text("auth.rs, line 7.")] ; "nudged_before_the_rest")]
    #[tokio::test]
    async fn a_cut_answer_is_reported_whole(parts: Vec<Turn>) {
        let cwd = TempDir::new().unwrap();
        let mut script = vec![Turn::Text(REPLY), Turn::tool(CALL, UNKNOWN_TOOL, json!({}))];
        script.extend(parts);
        let (host, _state) = scripted_host(script, HostSettings::default());
        let cli = Cli::parse_from(SDK_ARGS);
        let frontend = Frontend {
            name: CLIENT,
            kind: ClientKind::Sdk,
            attendance: Attendance::Unattended,
            config: StartConfig::default(),
            unattended_asks: None,
        };
        let mut session = HeadlessSession::open(host, &cli, cwd.path(), frontend)
            .await
            .expect(NOT_OPENED);
        let mut stream = ClaudeStream::new(false, claude_tool_name);

        for expected in [REPLY, WHOLE_ANSWER] {
            let input = PromptInput {
                text: PROMPT.into(),
                images: Vec::new(),
            };
            session
                .send(Command::Prompt { input })
                .await
                .expect(NOT_SENT);
            let result = loop {
                let event = session.next().await.expect(ENDED_EARLY);
                stream.on_event(session.view(), &event);
                let result = stream.drain().find_map(|output| match output {
                    Output::Result(result) => Some(result),
                    _ => None,
                });
                if let Some(result) = result {
                    break result;
                }
            };
            assert_eq!(result.result, expected);
        }
    }

    /// A stream the host ended before `SessionEnded` leaves the run's end
    /// unknown, so the caller learns how to resume it.
    #[test_case(true ; "cut_off_names_how_to_resume")]
    #[test_case(false ; "ended_session_is_not_cut_off")]
    #[tokio::test]
    async fn a_stream_cut_off_before_the_end_names_how_to_resume(cut: bool) {
        let cwd = TempDir::new().unwrap();
        let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
        let cli = Cli::parse_from(REMOTE_ARGS);
        let frontend = Frontend {
            name: CLIENT,
            kind: ClientKind::Print,
            attendance: Attendance::Unattended,
            config: StartConfig::default(),
            unattended_asks: None,
        };
        let mut session = HeadlessSession::open(host.clone(), &cli, cwd.path(), frontend)
            .await
            .expect(NOT_OPENED);
        match cut {
            true => host
                .detach(&session.subscription)
                .await
                .expect(NOT_DETACHED),
            false => {
                session.send(Command::EndInput).await.expect(NOT_SENT);
            }
        }
        while session.next().await.is_some() {}

        let hint = format!("-r {} --remote {REMOTE_TARGET}", session.id());
        let told = session
            .cut_off(&cli)
            .is_some_and(|message| message.contains(&hint));
        assert_eq!(told, cut, "{CUT_OFF_UNTOLD}");
    }
}
