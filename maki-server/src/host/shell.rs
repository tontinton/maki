//! The command lines clients run with `!`, in the session's folder. Each runs in
//! a task of its own, and the driver logs what it says. What the model has yet to
//! hear of them goes with the next prompt.

use std::collections::{HashMap, HashSet};
use std::future::{Future, poll_fn};
use std::path::PathBuf;
use std::task::Poll;

use maki_agent::user_shell::{self, Finished, told_as};
use maki_agent::{AgentConfig, AgentInput, CancelToken, CancelTrigger};
use maki_protocol::{
    ApiError, CommandAck, QueueItemId, RejectCode, SessionEvent, SessionView, ShellEnd, ShellId,
    ShellRun, ShellUpdate, SubscriptionId, ToolStatus,
};
use maki_providers::Message;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::log::EventLog;
use super::rejected;

const NOT_RUNNING: &str = "no command of the session runs under this id";
const CUT: &str = "output truncated";
const LOST: &str = "the host lost track of the command";
const NOTE_SEPARATOR: &str = "; ";
const TOO_MANY: &str = "too many commands of the session run at once, cancel one first";
/// One command fills at most this part of the log, whatever the config lets a
/// tool print.
const LOG_SHARE: usize = 16;
/// So all that run at once fill half the log at most.
const MAX_RUNNING: usize = LOG_SHARE / 2;

pub(super) struct Shells {
    config: AgentConfig,
    running: Vec<Running>,
    /// Results the model has yet to read, in the order the commands started. Kept
    /// beside the fold: a compaction may cut the place of a command nobody told
    /// the model of, or keep that of one whose message it took.
    results: Vec<ShellRun>,
    /// The prompt each result was last put ahead of.
    given: HashMap<ShellId, QueueItemId>,
}

/// Dropping it kills the command.
struct Running {
    id: ShellId,
    /// Who started it, and once somebody cancelled it who did.
    by: SubscriptionId,
    cancel: Option<CancelTrigger>,
    says: UnboundedReceiver<ShellUpdate>,
}

/// What a command said, `None` when its task is gone without a last word.
pub(super) struct Said {
    id: ShellId,
    update: Option<ShellUpdate>,
}

impl Said {
    pub(super) fn is_end(&self) -> bool {
        !matches!(self.update, Some(ShellUpdate::Output { .. }))
    }
}

impl Shells {
    pub(super) fn new(config: AgentConfig, retained_bytes: usize) -> Self {
        let max_output_bytes = config.max_output_bytes.min(retained_bytes / LOG_SHARE);
        Self {
            config: AgentConfig {
                max_output_bytes,
                ..config
            },
            running: Vec::new(),
            results: Vec::new(),
            given: HashMap::new(),
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        self.running.is_empty()
    }

    pub(super) fn start(
        &mut self,
        id: ShellId,
        command: String,
        hide_from_model: bool,
        cwd: PathBuf,
        by: &SubscriptionId,
        log: &mut EventLog,
    ) -> Result<CommandAck, ApiError> {
        if self.running.len() >= MAX_RUNNING {
            return Err(rejected(RejectCode::InvalidValue, TOO_MANY));
        }
        let started = ShellUpdate::Started {
            command: command.clone(),
            hide_from_model,
            after: log.view.root.transcript.last().map(|last| last.id.clone()),
        };
        log.publish(None, Some(by.clone()), told(&id, started));
        let (tell, says) = unbounded_channel();
        let (cancel, cancelled) = CancelToken::new();
        let config = self.config.clone();
        tokio::spawn(async move {
            let mut said = 0;
            let report = |output: &str| {
                if output.len() > said {
                    let delta = output[said..].to_owned();
                    let _ = tell.send(ShellUpdate::Output { delta });
                    said = output.len();
                }
            };
            let finished = user_shell::run(&command, Some(&cwd), &cancelled, &config, report).await;
            let _ = tell.send(ShellUpdate::Ended(end(&finished)));
        });
        self.running.push(Running {
            id,
            by: by.clone(),
            cancel: Some(cancel),
            says,
        });
        Ok(CommandAck::Accepted)
    }

    /// Its end follows once its processes are gone.
    pub(super) fn cancel(
        &mut self,
        id: &ShellId,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let running = self.running.iter_mut().find(|running| running.id == *id);
        let running = running.ok_or_else(|| rejected(RejectCode::NotRunning, NOT_RUNNING))?;
        if let Some(cancel) = running.cancel.take() {
            cancel.cancel();
            running.by = by.clone();
        }
        Ok(CommandAck::Accepted)
    }

    pub(super) fn cancel_all(&mut self) {
        for running in &mut self.running {
            running.cancel = None;
        }
    }

    pub(super) fn heard(&mut self) -> impl Future<Output = Said> {
        poll_fn(|cx| {
            for running in &mut self.running {
                if let Poll::Ready(update) = running.says.poll_recv(cx) {
                    let id = running.id.clone();
                    return Poll::Ready(Said { id, update });
                }
            }
            Poll::Pending
        })
    }

    pub(super) fn hear(&mut self, said: Said, log: &mut EventLog) {
        let is_end = said.is_end();
        let Said { id, update } = said;
        let Some(at) = self.running.iter().position(|running| running.id == id) else {
            return;
        };
        let update = update.unwrap_or_else(|| {
            ShellUpdate::Ended(ShellEnd {
                status: ToolStatus::Error,
                message: Some(LOST.into()),
            })
        });
        let by = self.running[at].by.clone();
        if is_end {
            self.running.remove(at);
        }
        log.publish(None, Some(by), told(&id, update));
        if is_end {
            let shells = &log.view.shells;
            let ran = shells.iter().find(|shell| shell.id == id);
            self.results
                .extend(ran.filter(|shell| !shell.hide_from_model).cloned());
            // One whose place is gone ran first.
            let started = |ran: &ShellRun| shells.iter().position(|shell| shell.id == ran.id);
            self.results.sort_by_key(started);
        }
    }

    /// Lets go of the result the last message said. Called at each step of the
    /// driver, which commits one at most, so a compaction right after finds it
    /// said.
    pub(super) fn settle(&mut self, view: &SessionView) {
        if let Some(last) = view.root.transcript.last() {
            self.results.retain(|shell| shell.id.0 != last.id.0);
        }
    }

    /// The user went back, so the model has yet to read what the clients still
    /// show and no message says. Nobody hears of a command that ran after that.
    pub(super) fn rewound(&mut self, view: &SessionView) {
        let ran = view.shells.iter();
        let ran = ran.filter(|shell| shell.ended.is_some() && !shell.hide_from_model);
        self.results = ran
            .filter(|shell| !says(view, &shell.id))
            .cloned()
            .collect();
    }

    /// Whether the session ran `id` already, so it is a resend. After a restart
    /// only the message the model got still knows it.
    pub(super) fn knows(&self, view: &SessionView, id: &ShellId) -> bool {
        view.shells.iter().any(|shell| shell.id == *id)
            || self.results.iter().any(|shell| shell.id == *id)
            || says(view, id)
    }

    /// Whether a result waits for a prompt to go with.
    pub(super) fn has_untold(&self) -> bool {
        !self.results.is_empty()
    }

    /// The prompts that have results ahead of them.
    pub(super) fn given_to(&self) -> impl Iterator<Item = &QueueItemId> {
        self.given.values()
    }

    /// Puts what the model has yet to hear ahead of `prompt`. What went with a
    /// prompt the agent has, one of `held`, stays with that one until its message
    /// lands or its run ended without it.
    pub(super) fn go_with(
        &mut self,
        (item, input): &mut (QueueItemId, AgentInput),
        held: &HashSet<QueueItemId>,
    ) {
        let untold = &self.results;
        self.given
            .retain(|id, _| untold.iter().any(|shell| shell.id == *id));
        let mut told = Vec::new();
        for shell in untold {
            let given = self.given.get(&shell.id);
            if given.is_none_or(|given| !held.contains(given)) {
                self.given.insert(shell.id.clone(), item.clone());
                told.push(result(shell));
            }
        }
        input.preamble.splice(0..0, told);
    }
}

fn told(id: &ShellId, update: ShellUpdate) -> SessionEvent {
    SessionEvent::Shell {
        id: id.clone(),
        update,
    }
}

/// Whether a message has the result of `id`, see [`result`].
fn says(view: &SessionView, id: &ShellId) -> bool {
    view.root.transcript.iter().any(|told| told.id.0 == id.0)
}

/// The message has the command's id, so a client shows one of the two. Whoever
/// shows only what the user typed gets the command line without its output.
fn result(shell: &ShellRun) -> Message {
    let ShellRun {
        id,
        command,
        output,
        ended,
        ..
    } = shell;
    let is_error = !matches!(ended, Some(end) if end.status == ToolStatus::Done);
    let note = ended.as_ref().and_then(|end| end.message.as_deref());
    let said = [output.as_str(), note.unwrap_or_default()];
    let said: Vec<&str> = said.into_iter().filter(|text| !text.is_empty()).collect();
    let text = told_as(command, &said.join("\n"), is_error);
    Message {
        message_id: Some(id.0.clone()),
        ..Message::user_display(text, format!("! {command}"))
    }
}

fn end(finished: &Finished) -> ShellEnd {
    let status = match &finished.end {
        user_shell::ShellEnd::Cancelled => ToolStatus::Cancelled,
        end if end.is_error() => ToolStatus::Error,
        _ => ToolStatus::Done,
    };
    let cut = finished.is_cut.then(|| CUT.to_owned());
    let notes: Vec<String> = cut.into_iter().chain(finished.end.message()).collect();
    ShellEnd {
        status,
        message: (!notes.is_empty()).then(|| notes.join(NOTE_SEPARATOR)),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::{self, File};
    use std::io;
    use std::path::Path;
    use std::sync::Arc;

    use futures::future::join;
    use maki_agent::{AgentMode, InputSource, SessionDefaults, SessionMailbox};
    use maki_config::PROJECT_DIR;
    use maki_protocol::{
        Ask, AskAnswer, AskId, AskKinds, Attendance, BackgroundMode, CancelTarget, ClientInfo,
        ClientKind, Command, CommandKey, CommittedMessage, Cursor, CursorSide, ExcludedTools,
        ListFilter, LiveState, OpenSession, PermissionAnswer, Policy, PromptInput, QuestionMode,
        Seq, Sequenced, SessionApi, SessionId, StartConfig, Subscriber, TrustAnswer, UiSupport,
        feature,
    };
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::task::{JoinHandle, spawn_blocking};

    use super::*;
    use crate::host::{HostParams, LocalHost, ended, mint, session_ref};
    use crate::persist::Keep;
    use crate::testing::{
        ScriptedProvider, ScriptedStack, Turn, Watch, asking_trust_host, guarded_call,
    };

    const SHELL: &str = "sh-1";
    const OTHER_SHELL: &str = "sh-2";
    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const THIRD: &str = "k-3";
    const CLIENT: &str = "shell-tests";
    const REPLY: &str = "done";
    const PRINTED: &str = "printed";
    const PRINT: &str = "echo printed";
    /// Each run adds a line.
    const COUNT: &str = "echo ran >> runs; echo printed";
    const RUNS: &str = "runs";
    /// Prints, then waits until somebody writes to the gate.
    const GATED: &str = "mkfifo gate; echo printed; read go < gate; echo after";
    const GATE: &str = "gate";
    const AFTER: &str = "after";
    /// A process below the shell holds the pipe open for as long as it lives.
    const HOLDS: &str = "mkfifo held; (echo up; exec sleep 1000) > held & echo printed; wait";
    const HELD: &str = "held";
    const GUARDED: &str = "toolu_guarded";
    const RESULT: &str = "the build finished";
    const ONCE: &str = "the model reads a result once";
    const HUNG_ON: &str = "it ended while it still had to run";

    struct Rig {
        host: Arc<LocalHost>,
        session: SessionId,
        cwd: TempDir,
        state: TempDir,
    }

    fn replies() -> Vec<Turn> {
        (0..4).map(|_| Turn::Text(REPLY)).collect()
    }

    fn host(turns: Vec<Turn>, keep: Keep, state: &TempDir) -> LocalHost {
        let stack = ScriptedStack::new(ScriptedProvider::new(turns));
        let storage = StateDir::from_path(state.path().to_path_buf());
        LocalHost::new(HostParams {
            keep,
            ..HostParams::new(Arc::new(stack), storage)
        })
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Wake,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        }
    }

    impl Rig {
        async fn new(turns: Vec<Turn>) -> (Self, Watch) {
            let state = TempDir::new().unwrap();
            Self::open(host(turns, Keep::Headless, &state), state).await
        }

        async fn open(host: LocalHost, state: TempDir) -> (Self, Watch) {
            let cwd = TempDir::new().unwrap();
            Self::open_in(host, state, cwd).await
        }

        async fn open_in(host: LocalHost, state: TempDir, cwd: TempDir) -> (Self, Watch) {
            let open = OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
                policy: policy(),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = host.open(open).await.unwrap().id;
            let rig = Self {
                host: Arc::new(host),
                session,
                cwd,
                state,
            };
            let watch = rig.watch().await;
            (rig, watch)
        }

        /// The session in a new process, after `end` ended it in the last one.
        async fn reopened(self, turns: Vec<Turn>) -> (Self, Watch) {
            let resume = OpenSession::Resume {
                id: self.session.clone(),
                cwd: None,
                policy: policy(),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let host = host(turns, Keep::Headless, &self.state);
            host.open(resume).await.unwrap();
            let rig = Self {
                host: Arc::new(host),
                ..self
            };
            let watch = rig.watch().await;
            (rig, watch)
        }

        async fn watch(&self) -> Watch {
            let subscriber = Subscriber {
                attendance: Attendance::Interactive,
                asks: AskKinds {
                    permission: true,
                    trust: true,
                    ..AskKinds::default()
                },
                ui: UiSupport::default(),
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Tui,
                },
            };
            Watch::attach(&*self.host, &self.session, subscriber).await
        }

        async fn send(
            &self,
            watch: &Watch,
            key: &str,
            command: Command,
        ) -> Result<CommandAck, ApiError> {
            let sent = self.host.send(&watch.id, CommandKey(key.into()), command);
            sent.await
        }

        async fn run(&self, watch: &Watch, command: Command) {
            let acked = self.send(watch, SHELL, command).await;
            assert_eq!(acked, Ok(CommandAck::Accepted));
        }

        async fn prompt(&self, watch: &mut Watch, key: &str) {
            self.send(watch, key, prompt()).await.unwrap();
            watch.run_ended().await;
        }

        async fn state(&self) -> Option<LiveState> {
            let filter = ListFilter {
                live_only: true,
                ..ListFilter::default()
            };
            let listed = self.host.list(filter).await.unwrap();
            listed[0].state.clone()
        }

        /// Returns once a process holds the pipe, with what resolves once every
        /// process that does is dead.
        async fn held(&self) -> JoinHandle<io::Result<String>> {
            let held = self.cwd.path().join(HELD);
            let held = spawn_blocking(move || File::open(held));
            let held = held.await.unwrap().unwrap();
            spawn_blocking(move || io::read_to_string(held))
        }

        fn let_go(&self) {
            fs::write(self.cwd.path().join(GATE), "go\n").unwrap();
        }
    }

    fn shell(command: &str) -> Command {
        Command::Shell {
            command: command.into(),
            hide_from_model: false,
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

    fn stop(id: &str) -> Command {
        let id = ShellId(id.into());
        Command::Cancel {
            target: CancelTarget::Shell { id },
        }
    }

    async fn shell_ended(watch: &mut Watch) -> ShellEnd {
        let ended = watch.find(|told| match &told.event {
            SessionEvent::Shell {
                update: ShellUpdate::Ended(end),
                ..
            } => Some(end.clone()),
            _ => None,
        });
        ended.await
    }

    async fn prints(watch: &mut Watch, text: &str) {
        while !watch
            .view
            .shells
            .iter()
            .any(|ran| ran.output.contains(text))
        {
            watch.find(|_| Some(())).await;
        }
    }

    fn done() -> ShellEnd {
        ShellEnd {
            status: ToolStatus::Done,
            message: None,
        }
    }

    /// The ids of what the model read from the user, oldest first.
    fn read_by_the_model(watch: &Watch) -> Vec<&str> {
        let transcript = watch.view.root.transcript.iter();
        let ids = transcript.map(|told| told.id.0.as_str());
        ids.filter(|id| [SHELL, OTHER_SHELL, FIRST, SECOND, THIRD].contains(id))
            .collect()
    }

    fn updates(watch: &Watch) -> Vec<&ShellUpdate> {
        let events = watch.seen.iter().map(|told| &told.event);
        events
            .filter_map(|event| match event {
                SessionEvent::Shell { update, .. } => Some(update),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn the_model_reads_a_result_with_the_next_prompt_once() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.run(&watch, shell(PRINT)).await;
        assert_eq!(shell_ended(&mut watch).await, done());
        rig.prompt(&mut watch, FIRST).await;
        rig.prompt(&mut watch, SECOND).await;

        assert_eq!(read_by_the_model(&watch), [SHELL, FIRST, SECOND], "{ONCE}");
        let told = &watch.view.root.transcript[0].message;
        let read = "I ran: $ echo printed\n\nOutput:\nprinted";
        assert_eq!(told.first_text_content(), Some(read));
        // A client that is no maki draws this, and the output is not for it.
        assert_eq!(told.user_text(), Some("! echo printed"));
        assert_eq!(rig.watch().await.view.shells, watch.view.shells);
    }

    #[tokio::test]
    async fn a_hidden_result_never_reaches_the_model() {
        let (rig, mut watch) = Rig::new(replies()).await;
        let hidden = Command::Shell {
            command: PRINT.into(),
            hide_from_model: true,
        };
        rig.run(&watch, hidden).await;
        shell_ended(&mut watch).await;
        rig.prompt(&mut watch, FIRST).await;

        assert_eq!(read_by_the_model(&watch), [FIRST]);
        let late = rig.watch().await;
        assert_eq!(late.view.shells[0].output, PRINTED);
    }

    #[tokio::test]
    async fn a_woken_run_leaves_the_result_to_the_prompt() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.run(&watch, shell(PRINT)).await;
        shell_ended(&mut watch).await;
        let id = session_ref(&rig.session).unwrap().id();
        SessionMailbox::notify(id, RESULT.into(), None, true).unwrap();
        watch.run_ended().await;
        assert_eq!(read_by_the_model(&watch), [""; 0]);

        rig.prompt(&mut watch, FIRST).await;
        assert_eq!(read_by_the_model(&watch), [SHELL, FIRST]);
    }

    /// The run waits for its permission meanwhile. The prompt is queued before the
    /// command ended or after, and either way the run reads both.
    #[test_case(true ; "that_queued_first")]
    #[test_case(false ; "that_came_later")]
    #[tokio::test]
    async fn a_prompt_that_joins_a_run_brings_the_result(queued_first: bool) {
        let (rig, mut watch) = Rig::new(vec![guarded_call(GUARDED), Turn::Text(REPLY)]).await;
        rig.send(&watch, FIRST, prompt()).await.unwrap();
        let ask: AskId = watch
            .find(|told| match &told.event {
                SessionEvent::Ask { id, .. } => Some(id.clone()),
                _ => None,
            })
            .await;
        rig.run(&watch, shell(GATED)).await;
        prints(&mut watch, PRINTED).await;
        if queued_first {
            rig.send(&watch, SECOND, prompt()).await.unwrap();
        }
        rig.let_go();
        shell_ended(&mut watch).await;
        if !queued_first {
            rig.send(&watch, SECOND, prompt()).await.unwrap();
        }
        let answer = AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        };
        rig.send(&watch, mint().as_str(), Command::Answer { ask, answer })
            .await
            .unwrap();
        watch.run_ended().await;

        assert_eq!(read_by_the_model(&watch), [FIRST, SHELL, SECOND], "{ONCE}");
        assert_eq!(watch.view.root.runs.len(), 1);
    }

    /// The end names who cancelled, and comes once nothing of it is alive.
    #[tokio::test]
    async fn a_cancel_kills_the_process_group() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.run(&watch, shell(HOLDS)).await;
        prints(&mut watch, PRINTED).await;
        let held = rig.held().await;
        let other = rig.watch().await;

        assert_eq!(
            rig.send(&other, FIRST, stop(SHELL)).await,
            Ok(CommandAck::Accepted)
        );
        assert_eq!(shell_ended(&mut watch).await.status, ToolStatus::Cancelled);
        assert_eq!(watch.seen.last().unwrap().by.as_ref(), Some(&other.id));
        held.await.unwrap().unwrap();

        let refused = rig.send(&other, SECOND, stop(SHELL)).await;
        assert_eq!(refused, Err(rejected(RejectCode::NotRunning, NOT_RUNNING)));
    }

    #[tokio::test]
    async fn a_close_kills_it_and_the_session_ends_after_it() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.run(&watch, shell(HOLDS)).await;
        prints(&mut watch, PRINTED).await;
        let held = rig.held().await;

        rig.host.close(rig.session.clone()).await.unwrap();
        held.await.unwrap().unwrap();
        watch.ready();
        let [.., end, last] = watch.seen.as_slice() else {
            panic!("the session ended without a word");
        };
        assert!(matches!(last.event, SessionEvent::SessionEnded { .. }));
        assert!(matches!(
            &end.event,
            SessionEvent::Shell {
                update: ShellUpdate::Ended(end),
                ..
            } if end.status == ToolStatus::Cancelled
        ));
    }

    /// No run holds it either.
    #[tokio::test]
    async fn it_goes_on_without_its_client() {
        let (rig, watch) = Rig::new(replies()).await;
        let mut other = rig.watch().await;
        rig.run(&watch, shell(GATED)).await;
        prints(&mut other, PRINTED).await;
        rig.host.detach(&watch.id).await.unwrap();
        let all = Command::Cancel {
            target: CancelTarget::All,
        };
        rig.send(&other, FIRST, all).await.unwrap();

        rig.let_go();
        assert_eq!(shell_ended(&mut other).await, done());
        assert!(other.view.shells[0].output.ends_with(AFTER));
    }

    #[test_case("head -c 200000 /dev/zero | tr '\\0' x" ; "one_long_line")]
    #[test_case("seq 1 100000" ; "many_lines")]
    #[tokio::test]
    async fn the_sum_of_the_output_is_capped(command: &str) {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.run(&watch, shell(command)).await;
        let end = shell_ended(&mut watch).await;
        assert_eq!(end.message.as_deref(), Some(CUT));

        let limits = AgentConfig::default();
        let output = &watch.view.shells[0].output;
        assert!(output.len() <= limits.max_output_bytes);
        assert!(output.lines().count() <= limits.max_output_lines);
        let deltas = updates(&watch)
            .into_iter()
            .filter_map(|update| match update {
                ShellUpdate::Output { delta } => Some(delta.as_str()),
                _ => None,
            });
        assert_eq!(deltas.collect::<String>(), *output);
    }

    #[test]
    fn a_command_takes_a_share_of_the_log_at_most() {
        let config = AgentConfig {
            max_output_bytes: usize::MAX,
            ..AgentConfig::default()
        };
        let shells = Shells::new(config, LOG_SHARE);
        assert_eq!(shells.config.max_output_bytes, 1);
    }

    /// What they print may fill the log and the memory.
    #[tokio::test]
    async fn only_so_many_run_at_once() {
        let (rig, watch) = Rig::new(replies()).await;
        let endless = |at: usize| (format!("sh-many-{at}"), shell("yes"));
        for (key, command) in (0..MAX_RUNNING).map(endless) {
            let acked = rig.send(&watch, &key, command).await;
            assert_eq!(acked, Ok(CommandAck::Accepted));
        }
        let refused = rig.send(&watch, SHELL, shell(PRINT)).await;
        assert_eq!(refused, Err(rejected(RejectCode::InvalidValue, TOO_MANY)));
        let (known, command) = endless(0);
        let again = rig.send(&watch, &known, command).await;
        assert_eq!(again, Ok(CommandAck::Accepted));
    }

    /// The folder of the session, which the process never went to.
    #[tokio::test]
    async fn it_runs_in_the_folder_of_the_session() {
        let state = TempDir::new().unwrap();
        let (rig, mut watch) = Rig::open(host(replies(), Keep::Tab, &state), state).await;
        rig.run(&watch, shell("pwd -P")).await;
        shell_ended(&mut watch).await;
        let elsewhere = TempDir::new().unwrap();
        let cwd = elsewhere.path().to_path_buf();
        rig.send(&watch, FIRST, Command::SetCwd { cwd })
            .await
            .unwrap();
        rig.send(&watch, OTHER_SHELL, shell("pwd -P"))
            .await
            .unwrap();
        shell_ended(&mut watch).await;

        let ran_in = |ran: &ShellRun| Path::new(&ran.output).to_path_buf();
        let folders: Vec<PathBuf> = watch.view.shells.iter().map(ran_in).collect();
        let expected = [&rig.cwd, &elsewhere].map(|dir| dir.path().canonicalize().unwrap());
        assert_eq!(folders, expected);
    }

    #[tokio::test]
    async fn a_command_that_never_starts_ends_all_the_same() {
        let (rig, mut watch) = Rig::new(replies()).await;
        fs::remove_dir(rig.cwd.path()).unwrap();
        rig.run(&watch, shell(PRINT)).await;
        let end = shell_ended(&mut watch).await;
        assert_eq!(end.status, ToolStatus::Error);
        assert!(end.message.is_some());
    }

    /// A resend runs nothing: while it runs, once it ended, and in the next
    /// process, which knows it by the message of its result.
    #[tokio::test]
    async fn a_resend_runs_nothing_again() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.run(&watch, shell(COUNT)).await;
        rig.run(&watch, shell(COUNT)).await;
        shell_ended(&mut watch).await;
        rig.run(&watch, shell(COUNT)).await;
        rig.prompt(&mut watch, FIRST).await;
        let started = |update: &&&ShellUpdate| matches!(update, ShellUpdate::Started { .. });
        assert_eq!(updates(&watch).iter().filter(started).count(), 1);
        rig.host.close(rig.session.clone()).await.unwrap();

        let (rig, mut watch) = rig.reopened(replies()).await;
        rig.run(&watch, shell(COUNT)).await;
        rig.prompt(&mut watch, SECOND).await;
        assert!(watch.view.shells.is_empty());
        let runs = fs::read_to_string(rig.cwd.path().join(RUNS)).unwrap();
        assert_eq!(runs.lines().count(), 1);
        assert_eq!(read_by_the_model(&watch), [SHELL, FIRST, SECOND]);
    }

    #[tokio::test]
    async fn a_result_the_model_has_not_read_dies_with_the_process() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.prompt(&mut watch, FIRST).await;
        rig.run(&watch, shell(PRINT)).await;
        shell_ended(&mut watch).await;
        rig.host.close(rig.session.clone()).await.unwrap();

        let (rig, mut watch) = rig.reopened(replies()).await;
        rig.prompt(&mut watch, SECOND).await;
        assert_eq!(read_by_the_model(&watch), [FIRST, SECOND]);
    }

    /// The rewind takes the message, and the clients still show the command.
    #[tokio::test]
    async fn a_rewind_that_leaves_the_command_tells_the_model_again() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.prompt(&mut watch, FIRST).await;
        rig.run(&watch, shell(PRINT)).await;
        shell_ended(&mut watch).await;
        rig.prompt(&mut watch, SECOND).await;
        let to = Cursor {
            message: watch.view.shells[0].after.clone().unwrap(),
            side: CursorSide::After,
        };
        rig.send(&watch, OTHER_SHELL, Command::Rewind { to })
            .await
            .unwrap();
        watch
            .find(|told| matches!(told.event, SessionEvent::HistoryReset { .. }).then_some(()))
            .await;
        assert_eq!(read_by_the_model(&watch), [FIRST]);

        rig.prompt(&mut watch, THIRD).await;
        assert_eq!(read_by_the_model(&watch), [FIRST, SHELL, THIRD]);

        // The file has the message under the id of the one that was cut.
        rig.host.close(rig.session.clone()).await.unwrap();
        let (_rig, watch) = rig.reopened(replies()).await;
        assert_eq!(read_by_the_model(&watch), [FIRST, SHELL, THIRD]);
    }

    /// The user went back to before it ran, and no client shows it any more.
    #[tokio::test]
    async fn a_rewind_past_the_command_takes_its_result() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.prompt(&mut watch, FIRST).await;
        rig.run(&watch, shell(PRINT)).await;
        shell_ended(&mut watch).await;
        let to = Cursor {
            message: watch.view.root.transcript[0].id.clone(),
            side: CursorSide::Before,
        };
        rig.send(&watch, OTHER_SHELL, Command::Rewind { to })
            .await
            .unwrap();

        rig.prompt(&mut watch, SECOND).await;
        assert!(watch.view.shells.is_empty());
        assert_eq!(read_by_the_model(&watch), [SECOND]);
    }

    /// The prompt is there before the agent cut anything. The model heard of the
    /// command before, or not yet.
    #[test_case(CursorSide::Before, false, [SECOND].as_slice() ; "that_takes_the_command")]
    #[test_case(CursorSide::After, true, [FIRST, SHELL, SECOND].as_slice() ; "that_leaves_the_command")]
    #[tokio::test]
    async fn a_prompt_right_behind_a_rewind_reads_what_is_left(
        side: CursorSide,
        is_read: bool,
        expected: &[&str],
    ) {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.prompt(&mut watch, FIRST).await;
        rig.run(&watch, shell(PRINT)).await;
        shell_ended(&mut watch).await;
        let transcript = &watch.view.root.transcript;
        let at = match side {
            CursorSide::After => transcript.last(),
            _ => transcript.first(),
        };
        let message = at.unwrap().id.clone();
        if is_read {
            rig.prompt(&mut watch, THIRD).await;
        }
        let to = Cursor { message, side };
        let rewind = rig.send(&watch, OTHER_SHELL, Command::Rewind { to });
        let (cut, prompted) = join(rewind, rig.send(&watch, SECOND, prompt())).await;
        cut.unwrap();
        prompted.unwrap();
        watch.run_ended().await;
        assert_eq!(read_by_the_model(&watch), expected);
    }

    /// The compaction takes the command's place in the transcript, and the message
    /// of a result that was read.
    #[test_case(false, [SHELL, SECOND].as_slice() ; "not_read_yet")]
    #[test_case(true, [SECOND].as_slice() ; "read_before")]
    #[tokio::test]
    async fn a_compaction_neither_loses_nor_repeats_a_result(is_read: bool, expected: &[&str]) {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.run(&watch, shell(PRINT)).await;
        shell_ended(&mut watch).await;
        if is_read {
            rig.prompt(&mut watch, FIRST).await;
        } else {
            let id = session_ref(&rig.session).unwrap().id();
            SessionMailbox::notify(id, RESULT.into(), None, true).unwrap();
            watch.run_ended().await;
        }
        let compact = Command::Compact { instructions: None };
        rig.send(&watch, OTHER_SHELL, compact).await.unwrap();
        watch.run_ended().await;
        assert!(watch.view.shells.is_empty());
        assert_eq!(read_by_the_model(&watch), [""; 0]);

        rig.prompt(&mut watch, SECOND).await;
        assert_eq!(read_by_the_model(&watch), expected);
    }

    /// A drain of the daemon waits for it, and so does the end of the input.
    #[tokio::test]
    async fn a_command_that_runs_is_work() {
        let (rig, mut watch) = Rig::new(replies()).await;
        rig.run(&watch, shell(GATED)).await;
        prints(&mut watch, PRINTED).await;
        assert_eq!(rig.state().await, Some(LiveState::Running));
        rig.send(&watch, FIRST, Command::EndInput).await.unwrap();
        assert_eq!(rig.state().await, Some(LiveState::Running), "{HUNG_ON}");
        let late = rig.send(&watch, OTHER_SHELL, shell(PRINT)).await;
        assert_eq!(late, Err(ended(&rig.session)));

        rig.let_go();
        assert_eq!(shell_ended(&mut watch).await, done());
        watch
            .find(|told| matches!(told.event, SessionEvent::SessionEnded { .. }).then_some(()))
            .await;
    }

    #[tokio::test]
    async fn it_waits_for_the_trust_of_its_folder() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let gated = cwd.path().join(PROJECT_DIR);
        fs::create_dir(cwd.path().join(".git")).unwrap();
        fs::create_dir(&gated).unwrap();
        fs::write(gated.join("init.lua"), "return {}").unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = asking_trust_host(ScriptedProvider::new(replies()), storage, cwd.path());
        let (rig, mut watch) = Rig::open_in(host, state, cwd).await;

        let refused = rig.send(&watch, SHELL, shell(PRINT)).await;
        assert!(matches!(
            refused,
            Err(ApiError::Rejected {
                code: RejectCode::InvalidValue,
                ..
            })
        ));
        let asks = &watch.view.asks;
        let ask = asks.iter().find(|ask| matches!(ask.ask, Ask::Trust { .. }));
        let answer = Command::Answer {
            ask: ask.unwrap().id.clone(),
            answer: AskAnswer::Trust {
                answer: TrustAnswer::NotNow,
            },
        };
        rig.send(&watch, FIRST, answer).await.unwrap();
        assert!(watch.view.shells.is_empty());

        rig.run(&watch, shell(PRINT)).await;
        assert_eq!(shell_ended(&mut watch).await, done());
    }

    #[tokio::test]
    async fn every_host_lists_it() {
        let (rig, _watch) = Rig::new(replies()).await;
        let features = &rig.host.info().features;
        for key in [feature::SHELL, feature::CANCEL_SHELL, feature::READ_QUOTA] {
            assert!(features.contains_key(key), "{key}");
        }
    }

    fn tell(view: &mut SessionView, event: SessionEvent) {
        view.apply(&Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event,
        });
    }

    /// It ran to its end, and no message says its result yet.
    fn ran(shells: &mut Shells, view: &mut SessionView, id: &str) {
        let started = ShellUpdate::Started {
            command: PRINT.into(),
            hide_from_model: false,
            after: view.root.transcript.last().map(|last| last.id.clone()),
        };
        for update in [started, ShellUpdate::Ended(done())] {
            tell(view, told(&ShellId(id.into()), update));
        }
        shells.results.extend(view.shells.last().cloned());
    }

    fn committed(message: Message) -> CommittedMessage {
        CommittedMessage {
            id: maki_protocol::MessageId(message.message_id.clone().unwrap()),
            message,
        }
    }

    fn goes_with(shells: &mut Shells, view: &SessionView, key: &str, held: &[&str]) -> Vec<String> {
        shells.settle(view);
        let input = AgentInput::from_defaults(
            key.into(),
            AgentMode::Build,
            Vec::new(),
            SessionDefaults::default(),
            InputSource::Tui,
        );
        let mut prompt = (QueueItemId(key.into()), input);
        let held = held
            .iter()
            .map(|held| QueueItemId((*held).into()))
            .collect();
        shells.go_with(&mut prompt, &held);
        let results = prompt.1.preamble.into_iter();
        results.filter_map(|told| told.message_id).collect()
    }

    /// The prompt it went with may be taken and never read, or lose its place to
    /// another.
    #[test]
    fn a_result_is_with_one_prompt_at_a_time() {
        let mut shells = Shells::new(AgentConfig::default(), usize::MAX);
        let mut view = SessionView::default();
        ran(&mut shells, &mut view, SHELL);
        assert_eq!(goes_with(&mut shells, &view, FIRST, &[]), [SHELL]);
        ran(&mut shells, &mut view, OTHER_SHELL);
        assert_eq!(
            goes_with(&mut shells, &view, SECOND, &[FIRST]),
            [OTHER_SHELL]
        );
        assert_eq!(
            goes_with(&mut shells, &view, SECOND, &[]),
            [SHELL, OTHER_SHELL]
        );

        let message = committed(result(&view.shells[0]));
        tell(&mut view, SessionEvent::MessageCommitted(message));
        assert_eq!(goes_with(&mut shells, &view, THIRD, &[]), [OTHER_SHELL]);
    }

    /// A plugin that writes the compaction may keep the message the command ran
    /// behind, so the clients still show the command.
    #[test]
    fn a_compaction_that_keeps_its_place_repeats_no_result() {
        let mut shells = Shells::new(AgentConfig::default(), usize::MAX);
        let mut view = SessionView::default();
        let place = committed(Message {
            message_id: Some(FIRST.into()),
            ..Message::user(REPLY.into())
        });
        tell(&mut view, SessionEvent::MessageCommitted(place.clone()));
        ran(&mut shells, &mut view, SHELL);
        let message = committed(result(&view.shells[0]));
        tell(&mut view, SessionEvent::MessageCommitted(message));
        shells.settle(&view);

        let compacted = SessionEvent::HistoryReset {
            keep_through: None,
            messages: vec![place],
        };
        tell(&mut view, compacted);
        assert_eq!(view.shells.len(), 1);
        assert_eq!(
            goes_with(&mut shells, &view, SECOND, &[]),
            [""; 0],
            "{ONCE}"
        );
    }
}
