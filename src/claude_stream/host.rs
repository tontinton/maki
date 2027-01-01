//! The session a headless run drives, on a `LocalHost` of its own built from
//! the startup stack, and the subscription it is driven through.

use std::path::Path;
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail, eyre};
use futures::StreamExt;
use maki_agent::agent::FYI_NOTICES;
use maki_config::UnattendedAsks;
use maki_protocol::{
    ApiError, AskKinds, ClientInfo, ClientKind, Command, CommandAck, CommandKey, EventStream,
    ExcludedTools, HostInfo, Policy, QuestionMode, Sequenced, SessionApi, SessionEvent, SessionId,
    SessionTotals, SessionView, StartConfig, SubscribeRequest, Subscriber, SubscriptionId,
};
use maki_providers::Role;
use maki_server::services::mcp::McpStartup;
use maki_server::{HostParams, HostSettings, LocalHost, LuaHost, background_after_input};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::output::UNWRITTEN;

use super::{add, since};
use crate::bootstrap::{Bootstrap, Launch, Stack, report_warnings};
use crate::cli::Cli;
use crate::resume::{self, Opened};
use crate::setup;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const OPEN_FAILED: &str = "open the session";
const STREAM_ENDED: &str = "the stream ended before the session did";
const NOT_CAUGHT_UP: &str = "the stream ended before the session caught up";

/// Who drives a headless session, and what it starts with.
pub struct Frontend {
    pub name: &'static str,
    pub kind: ClientKind,
    /// The asks it answers. At most permissions: `-p` and the SDK offer no
    /// `question` tool and settle login and trust before the session starts.
    /// One that answers none leaves them to `unattended_asks`.
    pub asks: AskKinds,
    pub config: StartConfig,
    /// What an ask nobody attends does. `None` keeps the config's.
    pub unattended_asks: Option<UnattendedAsks>,
}

pub struct HeadlessSession {
    host: Arc<LocalHost>,
    id: SessionId,
    subscription: SubscriptionId,
    feed: Feed,
    /// Whether `SessionEnded` came, else the stream was cut off.
    ended: bool,
}

impl HeadlessSession {
    /// Opens the session the run's flags name. It always starts on the model
    /// of the startup stack, also one that ran on another.
    pub async fn start(boot: &Bootstrap, mut frontend: Frontend) -> Result<Self> {
        let Stack { model, config, .. } = &boot.stack;
        frontend.config.model = Some(model.spec());
        frontend.config.fast = Some(config.session_defaults.fast);
        let host = local_host(boot, frontend.unattended_asks);
        let Launch {
            cli, cwd, storage, ..
        } = &boot.launch;
        Self::open(host, cli, cwd, frontend, storage).await
    }

    /// Opens the session `cli` names on `host`, which has its files in `storage`, and
    /// subscribes to it, caught up.
    pub async fn open(
        host: Arc<LocalHost>,
        cli: &Cli,
        cwd: &Path,
        frontend: Frontend,
        storage: &StateDir,
    ) -> Result<Self> {
        let policy = Policy {
            background: background_after_input(cli.background_wait()),
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        };
        let opened = resume::open(&*host, cli, cwd, policy, frontend.config, Some(storage));
        let Opened {
            info,
            start_type,
            notice,
        } = opened.await.context(OPEN_FAILED)?;
        host.runs_only(&info.id);
        report_warnings(notice);
        setup::report_session_start(start_type, Some(&info.id));
        let client = ClientInfo {
            name: frontend.name.into(),
            version: VERSION.into(),
            kind: frontend.kind,
        };
        let subscription = host
            .subscribe(SubscribeRequest {
                session: info.id.clone(),
                subscriber: Subscriber {
                    asks: frontend.asks,
                    client,
                },
                resume: None,
                rebind: None,
            })
            .await
            .map_err(|e| eyre!(e.describe(&host.info())))
            .context("subscribe to the session")?;
        let mut feed = Feed::new(subscription.events);
        if !feed.catch_up().await {
            bail!(NOT_CAUGHT_UP);
        }
        Ok(Self {
            host,
            id: info.id,
            subscription: subscription.id,
            feed,
            ended: false,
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
        self.host.send(&self.subscription, key, command).await
    }

    /// The next live event, folded into [`Self::view`]. `None` once the
    /// session ended or the stream was cut off. Cancel safe.
    pub async fn next(&mut self) -> Option<Sequenced> {
        let event = self.feed.next().await?;
        self.ended |= matches!(event.event, SessionEvent::SessionEnded { .. });
        Some(event)
    }

    /// Why the stream ended before the session did, `None` once it ended.
    pub fn cut_off(&self) -> Option<String> {
        (!self.ended).then(|| format!("{STREAM_ENDED} (session {})", self.id))
    }

    /// What to say when nobody reads stdout any more.
    pub fn unwritten(&self) -> String {
        format!("{UNWRITTEN} (session {})", self.id)
    }

    /// For every run, as the process goes next: names a session that is not on disk. One that
    /// did not end by itself stops its work first.
    pub async fn end(&self) {
        self.host.end().await;
    }

    /// What this process spent of the session's final `totals`.
    pub fn spent(&self, totals: &SessionTotals) -> SessionTotals {
        since(totals, &self.feed.carried)
    }
}

/// The process's own host for a headless run, which ends its sessions
/// when the run lets it go or a signal stops it.
fn local_host(boot: &Bootstrap, unattended_asks: Option<UnattendedAsks>) -> Arc<LocalHost> {
    let (launch, stack) = (&boot.launch, &boot.stack);
    let factory = stack.session_factory(launch, McpStartup::Ready, boot.stop());
    Arc::new(LocalHost::new(HostParams {
        lua: Some(LuaHost::shared(stack.plugin_host.event_handle())),
        settings: HostSettings {
            unattended_asks: unattended_asks.unwrap_or(stack.config.unattended_asks),
            custom_commands: !launch.cli.no_commands,
            // It prints what happens from here on.
            earlier_bytes: 0,
            // Its caller waits for a result or an error, and cannot switch.
            ends_without_model: true,
            ..HostSettings::default()
        },
        ..HostParams::new(Arc::new(factory), launch.storage.clone())
    }))
}

/// A subscription's events, its catch-up folded silently: what it restates
/// already went out.
struct Feed {
    view: SessionView,
    events: EventStream,
    /// The spend the session had before this process opened it.
    carried: SessionTotals,
    /// Whether the model answered in the last run that started.
    answered: bool,
}

impl Feed {
    fn new(events: EventStream) -> Self {
        Self {
            view: SessionView::default(),
            events,
            carried: SessionTotals::default(),
            answered: false,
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
        report_warnings(self.warning(&event));
        self.fold(&event);
        Some(event)
    }

    /// What stderr says: how the session opened, like on another model than it
    /// ran on, and what a run tells before its model answers, like a list of
    /// models nobody could read. Only what the user can act on.
    fn warning(&mut self, event: &Sequenced) -> Option<String> {
        if event.origin.is_some() {
            return None;
        }
        match &event.event {
            SessionEvent::Notice { text }
                if !self.answered && !FYI_NOTICES.contains(&text.as_str()) =>
            {
                return Some(text.clone());
            }
            SessionEvent::RunStarted { .. } => self.answered = false,
            SessionEvent::MessageCommitted(committed) => {
                self.answered |= committed.message.role == Role::Assistant;
            }
            _ => {}
        }
        None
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
    use clap::Parser;
    use futures::stream;
    use maki_protocol::{
        CommittedMessage, Encoder, MessageId, Origin, PromptInput, RunCause, RunId, Seq, ToolCallId,
    };
    use maki_providers::Message;
    use maki_server::testing::{Turn, scripted_host};
    use maki_storage::sessions::SessionClaim;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::claude_stream::{ClaudeStream, Output, claude_tool_name};

    const TITLE: &str = "from the catch-up";
    const LIVE_DRAFT: &str = "typed after the catch-up";
    const SDK_ARGS: [&str; 4] = ["maki", "-p", "--input-format", "stream-json"];
    const PRINT_ARGS: [&str; 2] = ["maki", "-p"];
    const OPENING: &str = "the session opened on another model";
    const UNLISTED: &str = "the list of models cannot be read";
    const UNLISTED_AGAIN: &str = "nor can the list of the next model";
    const ABOUT_THE_RUN: &str = "the model gave an empty answer";
    const CLIENT: &str = "headless-test";
    const PROMPT: &str = "fix the build";
    const REPLY: &str = "fixed";
    const CALL: &str = "toolu_1";
    const UNKNOWN_TOOL: &str = "no_such_tool";
    const WHOLE_ANSWER: &str = "The bug is in auth.rs, line 7.";
    const NOT_OPENED: &str = "the session opens";
    const HELD: &str = "another run holds the session";
    const NOT_SENT: &str = "the command is taken";
    const ENDED_EARLY: &str = "the stream ended before the run did";
    const NOT_DETACHED: &str = "the host lets the subscription go";
    const CUT_OFF_UNTOLD: &str = "a stream cut off names its session, an ended one says nothing";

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

    #[test_case(None, &[OPENING, UNLISTED, UNLISTED_AGAIN] ; "of_the_session")]
    #[test_case(Some(subagent()), &[] ; "of_a_subagent")]
    fn notices_are_warnings_until_the_model_answers(origin: Option<Origin>, expected: &[&str]) {
        let notice = |text: &str| SessionEvent::Notice { text: text.into() };
        let answer = SessionEvent::MessageCommitted(CommittedMessage {
            id: MessageId(CALL.into()),
            message: Message {
                role: Role::Assistant,
                ..Message::default()
            }
            .into(),
        });
        let events = [
            notice(OPENING),
            run_started(),
            notice(UNLISTED),
            notice(FYI_NOTICES[0]),
            answer,
            notice(ABOUT_THE_RUN),
            run_started(),
            notice(UNLISTED_AGAIN),
        ];
        let mut feed = Feed::new(Box::pin(stream::empty()));

        let warnings: Vec<_> = events
            .into_iter()
            .filter_map(|event| {
                feed.warning(&Sequenced {
                    origin: origin.clone(),
                    ..root(event)
                })
            })
            .collect();

        assert_eq!(warnings, expected);
    }

    fn run_started() -> SessionEvent {
        SessionEvent::RunStarted {
            run: RunId(PROMPT.into()),
            cause: RunCause::Wake,
        }
    }

    fn subagent() -> Origin {
        Origin {
            child: SessionId(CALL.into()),
            parent_tool_call: ToolCallId(CALL.into()),
            depth: 1,
        }
    }

    /// In the folder of its `state`.
    async fn open(host: Arc<LocalHost>, state: &TempDir, args: &[&str]) -> Result<HeadlessSession> {
        let storage = StateDir::from_path(state.path().to_path_buf());
        let frontend = Frontend {
            name: CLIENT,
            kind: ClientKind::Print,
            asks: AskKinds::default(),
            config: StartConfig::default(),
            unattended_asks: None,
        };
        let cli = Cli::parse_from(args);
        HeadlessSession::open(host, &cli, state.path(), frontend, &storage).await
    }

    /// As at the start of a TUI.
    #[tokio::test]
    async fn a_session_of_another_maki_is_named_with_its_process() {
        let (host, state) = scripted_host(Vec::new(), HostSettings::default());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let held = SessionClaim::fresh(&storage);
        let busy = SessionClaim::acquire(held.id(), &storage).expect_err(HELD);
        let id = held.id().to_string();

        let refused = open(host, &state, &["maki", "-p", "-r", &id]).await;

        let said = format!("{:#}", refused.err().expect(HELD));
        assert!(said.contains(&busy.to_string()), "{said}");
    }

    /// The agent asks for the rest of a cut answer, and again after an empty
    /// turn, so its real prompts must not pass for something new to answer.
    #[test_case(vec![Turn::Cut("The bug is in "), Turn::Cut("auth.rs, "), Turn::Text("line 7.")] ; "cut_twice")]
    #[test_case(vec![Turn::Cut("The bug is in "), Turn::Text(""), Turn::Text("auth.rs, line 7.")] ; "nudged_before_the_rest")]
    #[tokio::test]
    async fn a_cut_answer_is_reported_whole(parts: Vec<Turn>) {
        let mut script = vec![Turn::Text(REPLY), Turn::tool(CALL, UNKNOWN_TOOL, json!({}))];
        script.extend(parts);
        let (host, state) = scripted_host(script, HostSettings::default());
        let opened = open(host, &state, &SDK_ARGS).await;
        let mut session = opened.expect(NOT_OPENED);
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
    /// unknown, so the caller learns which session to look at.
    #[test_case(true ; "cut_off_names_its_session")]
    #[test_case(false ; "ended_session_is_not_cut_off")]
    #[tokio::test]
    async fn a_stream_cut_off_before_the_end_names_its_session(cut: bool) {
        let (host, state) = scripted_host(Vec::new(), HostSettings::default());
        let opened = open(host.clone(), &state, &PRINT_ARGS).await;
        let mut session = opened.expect(NOT_OPENED);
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

        let told = session
            .cut_off()
            .is_some_and(|message| message.contains(&session.id().0));
        assert_eq!(told, cut, "{CUT_OFF_UNTOLD}");
    }
}
