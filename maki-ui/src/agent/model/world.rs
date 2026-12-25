//! The tab, its host and a second client, and what each step does to them.

use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use crossterm::event::KeyCode;
use futures::{FutureExt, StreamExt};
use maki_agent::channel::try_recv;
use maki_agent::permissions::PermissionManager;
use maki_agent::session::Resumed;
use maki_agent::tools::{ToolRegistry, ToolSource};
use maki_agent::{
    AgentConfig, AgentEvent, CompactTrigger, HostPrompt, McpConfigErrors, McpSnapshotReader,
    SharedMessages, ToolOutputLines,
};
use maki_config::project::{self, TrustMode};
use maki_config::{PermissionsConfig, SessionDefaults, UiConfig};
use maki_lua::test_support::{RequestProbe, probed_event_handle};
use maki_lua::{HintReader, InputRulesReader, KeymapReader, LuaCommandReader};
use maki_protocol::{
    CancelTarget, ClientInfo, ClientKind, Command, CommandKey, Cursor, CursorSide, MessageId,
    PlanFile, PromptInput, QueueItemId, RunId, RunRecord, SessionApi, SessionEvent, SessionId,
    SessionView, SubscribeRequest, Subscriber, Subscription, SubscriptionId,
};
use maki_providers::{AgentError, ContentBlock, Message, Role, Timeouts};
use maki_server::{AttachedStack, AttachingHost};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use tempfile::TempDir;
use tokio::sync::mpsc::unbounded_channel;
use tokio::task::{JoinHandle, yield_now};
use tokio::time::sleep;

use super::Step::{
    Call, CallInBackground, Cancel, Draft, EndWork, Fail, Finish, Hear, HearAll, New, Overload,
    Pass, PhoneCancelAll, PhoneCancelItem, PhoneCancelRun, PhoneCompact, PhoneDraft, PhoneMove,
    PhonePrompt, PhoneRemove, PhoneRewind, PhoneSteer, Remove, Rewind, Run, RunAll, Say, Tap, Type,
    TypeCompact, TypeInPlanMode, Wait,
};
use super::script::{PLUGIN, Probe, Script, TOOL, Work, end_work, forget_work};
use super::{Feed, Step, outline, pick, trace};
use crate::OpenSession;
use crate::agent::shared_queue::mint_key;
use crate::agent::{AgentDeps, HostUpdate, TabSession, TabStart, tui_subscriber};
use crate::app::tests::enter_runtime;
use crate::app::{App, Mode, Msg, QueuedMessage, SubmitOutcome};
use crate::components::rewind_picker::{RewindEntry, RewindPicker, RewindPickerAction};
use crate::components::{Action, DisplayRole, key, test_model};
use crate::event_loop::{SessionStatus, SessionTab};
use crate::storage_writer::StorageWriter;

const CWD: &str = "/tmp";
const PHONE: &str = "phone";
const NEW_COMMAND: &str = "/new!";
const COMPACT_COMMAND: &str = "/compact";
const DRAFT_KEY: char = 'd';
const PHONE_DRAFT: &str = "typed on the phone";
const REFUSED: &str = "the model refused";
const OVERLOADED: u16 = 529;
const INPUT_HISTORY_SIZE: usize = 100;
const NO_STATE_DIR: &str = "the test needs a state directory of its own";
const PHONE_CUT_OFF: &str = "the host takes no second client";
const NOT_JUST_TYPED: &str = "the phone sends the prompt it just typed";
const STILL_THE_OLD_SESSION: &str = "/new opened no session";
const DRAINED_WITH_PROMPTS: &str = "the tab heard the queue drained with prompts in it";
const DRAINED_TWICE: &str = "the tab heard the queue drained twice";
const TAKEN_FOR_ITS_OWN: &str = "the tab takes another client's prompt for its own";

/// Longer than a frame, a retry's backoff and any wait of a session's end.
/// The clock is paused, so it passes once nothing else is left to do.
pub(super) const A_WHILE: Duration = Duration::from_secs(60);
const A_TICK: Duration = Duration::from_millis(1);
/// How often the world may come to rest and find more to do.
pub(super) const MAX_ROUNDS: usize = 200;

/// Another client of the tab's session. It sends without waiting for the
/// host's answer, so its commands interleave with the tab's.
pub(super) struct Phone {
    host: Arc<AttachingHost>,
    session: SessionId,
    subscription: Subscription,
    view: SessionView,
    /// A cancel of all or a rewind the host has yet to answer. It hits what is
    /// there once it lands.
    stopping: Vec<(Fate, JoinHandle<()>)>,
}

fn phone_request(session: &SessionId, rebind: Option<SubscriptionId>) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber: Subscriber {
            client: ClientInfo {
                name: PHONE.into(),
                version: String::new(),
                kind: ClientKind::Acp,
            },
            ..tui_subscriber()
        },
        resume: None,
        rebind,
    }
}

impl Phone {
    async fn attach(host: &Arc<AttachingHost>, session: SessionId) -> Self {
        let subscription = host
            .api()
            .subscribe(phone_request(&session, None))
            .await
            .expect(PHONE_CUT_OFF);
        Self {
            host: Arc::clone(host),
            session,
            subscription,
            view: SessionView::default(),
            stopping: Vec::new(),
        }
    }

    /// Reads what reached it by now. A stream the host dropped starts over
    /// from the fold.
    pub(super) async fn look(&mut self) -> &SessionView {
        for _ in 0..MAX_ROUNDS {
            match self.subscription.events.next().now_or_never() {
                Some(Some(told)) => self.view.apply(&told),
                Some(None) => {
                    let request = phone_request(&self.session, Some(self.subscription.id.clone()));
                    let Ok(again) = self.host.api().subscribe(request).await else {
                        break;
                    };
                    self.subscription = again;
                    self.view = SessionView::default();
                }
                None => break,
            }
        }
        &self.view
    }

    fn post(&self, command: Command) -> (CommandKey, JoinHandle<()>) {
        let key = mint_key();
        let (host, by) = (Arc::clone(&self.host), self.subscription.id.clone());
        let named = key.clone();
        let sent = tokio::spawn(async move {
            // A refusal is as good as an ack: it changes nothing.
            let _ = host.api().send(&by, named, command).await;
        });
        (key, sent)
    }

    /// Returns the item the command queues, if it does.
    fn send(&self, command: Command) -> QueueItemId {
        QueueItemId(self.post(command).0.0)
    }

    fn stop(&mut self, command: Command, fate: Fate) {
        let (_, sent) = self.post(command);
        self.stopping.push((fate, sent));
    }

    /// The session as a client that attaches now is told it.
    pub(super) async fn fold(&self) -> SessionView {
        let mut fresh = self
            .host
            .api()
            .subscribe(phone_request(&self.session, None))
            .await
            .expect(PHONE_CUT_OFF);
        let mut view = SessionView::default();
        while let Some(told) = fresh.events.next().await {
            if matches!(told.event, SessionEvent::ReplayComplete) {
                break;
            }
            view.apply(&told);
        }
        let _ = self.host.api().detach(&fresh.id).await;
        view
    }
}

/// Why a prompt need not run, or show.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Fate {
    /// The user took it out of the queue.
    Removed,
    /// The user hit Esc before it was over.
    Cut,
    /// A client cut the session back while it waited or ran.
    Rewound,
    /// Another client dropped it.
    Dropped,
}

pub(super) struct Prompt {
    pub(super) text: String,
    pub(super) by_tab: bool,
    /// Every item it went out under. A rewind sends it again.
    pub(super) items: Vec<QueueItemId>,
    pub(super) fate: Option<Fate>,
    /// The tab said what became of it.
    pub(super) told: bool,
    /// It waited as the user asked for a rewind, so it goes out again if a run
    /// took it before the cut.
    awaits_cut: bool,
}

/// What of the chat the test knows: the prompts, the words of the replies and
/// the calls, in order.
pub(super) type Words = Vec<String>;

/// Whether it is a prompt, a word of a reply or a call.
fn is_followed(word: &str) -> bool {
    word.starts_with(['p', 'q', 'r', 'c']) && word[1..].starts_with(|it: char| it.is_ascii_digit())
}

fn words_of(text: &str) -> impl Iterator<Item = String> {
    text.split_whitespace()
        .filter(|word| is_followed(word))
        .map(str::to_owned)
}

pub(super) fn message_words(message: &Message) -> Words {
    let mut words = Words::new();
    for block in message.content.iter().filter(|_| !message.is_from_host()) {
        match block {
            ContentBlock::Text { text } => words.extend(words_of(text)),
            ContentBlock::ToolUse { id, .. } => words.push(id.clone()),
            _ => {}
        }
    }
    words
}

pub(super) fn transcript_words(view: &SessionView) -> Words {
    let transcript = view.root.transcript.iter();
    transcript
        .flat_map(|told| message_words(&told.message))
        .collect()
}

pub(super) fn chat_words(app: &mut App) -> Words {
    let chat = app.main_chat();
    let mut words = Words::new();
    for row in (0..chat.message_count()).filter_map(|index| chat.message_at(index)) {
        match &row.role {
            DisplayRole::User | DisplayRole::Assistant => words.extend(words_of(&row.text)),
            DisplayRole::Tool(call) => words.push(call.id.clone()),
            _ => {}
        }
    }
    words.extend(words_of(chat.streaming_text()));
    words
}

pub(super) fn open_run(view: &SessionView) -> Option<&RunRecord> {
    view.root.runs.last().filter(|it| it.ended.is_none())
}

/// A session `/new` left.
pub(super) struct Left {
    pub(super) id: MakiId,
    /// What the user sent there and nobody took back.
    pub(super) prompts: Vec<String>,
    /// What was in its transcript until then.
    pub(super) said: HashSet<String>,
    /// Its transcript, which its host brings to an end.
    pub(super) history: SharedMessages,
    /// The other client, which hears it to its end, and what it has to hear of the
    /// plan file. `None` if its stream may drop.
    pub(super) heard: Option<(Phone, Option<PlanFile>)>,
}

pub(super) struct World {
    feed: Feed,
    pub(super) tab: SessionTab,
    pub(super) script: Script,
    pub(super) phone: Phone,
    pub(super) plugins: RequestProbe,
    /// Whether plugins heard a turn start and not yet end.
    pub(super) in_turn: bool,
    /// How many turns of the session they heard end.
    pub(super) turns: usize,
    pub(super) prompts: Vec<Prompt>,
    pub(super) typed: usize,
    /// What the tab sent whose end it has not heard.
    pub(super) waiting: HashSet<QueueItemId>,
    /// What the user took out of the queue, to send it again or for good.
    pub(super) removed: HashSet<QueueItemId>,
    /// The compactions the phone asked for.
    pub(super) phone_items: Vec<QueueItemId>,
    /// Items and runs some client meant to stop.
    pub(super) stopped_items: HashSet<QueueItemId>,
    pub(super) stopped_runs: HashSet<RunId>,
    /// Those of them the tab no longer follows, since Esc or its rewind.
    pub(super) left_items: HashSet<QueueItemId>,
    pub(super) left_runs: HashSet<RunId>,
    /// The run that said each word, as the tab heard it.
    pub(super) said_in: HashMap<String, RunId>,
    /// What was in the transcript as the tab was told it.
    pub(super) committed: HashSet<String>,
    /// What was in the transcript as the host has it.
    pub(super) said: HashSet<String>,
    /// Every item the tab sent.
    pub(super) known: HashSet<QueueItemId>,
    /// What the tab saw leave the host's queue, for a run it has yet to hear of.
    pub(super) handed: HashSet<QueueItemId>,
    /// What the sessions before this one said.
    pub(super) stale: HashSet<String>,
    /// A run ended, and the tab has yet to hear that nothing is left.
    pub(super) undrained: bool,
    /// The tab took a fold, which tells no single end.
    pub(super) resynced: bool,
    pub(super) compacted: bool,
    /// What the summaries say, which are no replies.
    pub(super) summaries: HashSet<String>,
    pub(super) rewound: bool,
    /// The phone set the draft of a session, this one or one left.
    phone_drafts: bool,
    pub(super) failed: Option<String>,
    pub(super) left: Vec<Left>,
    pub(super) writer: Arc<StorageWriter>,
    pub(super) storage: StateDir,
    pub(super) _state: TempDir,
}

impl World {
    pub(super) async fn new(feed: Feed, tail: u32) -> Self {
        forget_work();
        let source = ToolSource {
            plugin: Arc::from(PLUGIN),
        };
        let _ = ToolRegistry::global().register(Arc::new(Probe), source);
        let state = TempDir::new().expect(NO_STATE_DIR);
        let storage = StateDir::from_path(state.path().to_path_buf());
        // Writes to disk run elsewhere, so they neither hold up the clock nor
        // take a turn between the tasks under test.
        let writer = {
            let _elsewhere = enter_runtime();
            Arc::new(StorageWriter::new(storage.clone(), unbounded_channel().0))
        };
        let permissions = Arc::new(PermissionManager::new(
            PermissionsConfig {
                yolo: true,
                ..PermissionsConfig::default()
            },
            PathBuf::from(CWD),
            project::resolve_noninteractive(CWD.as_ref(), TrustMode::Session).project_config,
            Arc::default(),
        ));
        let stack = AttachedStack {
            config: AgentConfig {
                compaction_keep_recent: tail,
                ..AgentConfig::default()
            },
            tool_output_lines: ToolOutputLines::default(),
            permissions: Arc::clone(&permissions),
            mcp: None,
            timeouts: Timeouts::default(),
            model_policy: Arc::default(),
            host_prompt: HostPrompt::default(),
        };
        let host = Arc::new(AttachingHost::new(feed.params(storage.clone()), stack));
        host.save_through(&writer);
        let script = Script::default();
        let model = test_model();
        let open = OpenSession::fresh(&model.spec(), CWD, &storage);
        let id = open.session.id;
        let (handle, plugins) = probed_event_handle();
        let mut app = App::new(
            &model,
            open,
            storage.clone(),
            Arc::new(ArcSwapOption::empty()),
            Arc::default(),
            McpSnapshotReader::empty(),
            McpConfigErrors::new(PathBuf::new()),
            LuaCommandReader::empty(),
            KeymapReader::empty(),
            HintReader::empty(),
            InputRulesReader::empty(),
            Arc::clone(&writer),
            UiConfig::default(),
            SessionDefaults::default(),
            INPUT_HISTORY_SIZE,
            permissions,
            Arc::from([]),
            handle.clone(),
        );
        let deps = AgentDeps {
            mcp_config_errors: McpConfigErrors::new(PathBuf::new()),
            host: Arc::clone(&host),
            connector: Some(Arc::new(script.clone())),
        };
        let session = TabSession::open(
            TabStart::of(&app),
            Resumed::empty(SessionRef::from(id)),
            handle,
            deps,
        );
        session.stream.keep_deltas_from_the_tab();
        session.apply_to_app(&mut app);
        let phone = Phone::attach(&host, SessionId(id.to_string())).await;
        sleep(A_TICK).await;
        Self {
            feed,
            tab: SessionTab::new(app, session),
            script,
            phone,
            plugins,
            in_turn: false,
            turns: 0,
            prompts: Vec::new(),
            typed: 0,
            waiting: HashSet::new(),
            removed: HashSet::new(),
            phone_items: Vec::new(),
            stopped_items: HashSet::new(),
            stopped_runs: HashSet::new(),
            left_items: HashSet::new(),
            left_runs: HashSet::new(),
            said_in: HashMap::new(),
            committed: HashSet::new(),
            said: HashSet::new(),
            known: HashSet::new(),
            handed: HashSet::new(),
            stale: HashSet::new(),
            undrained: false,
            resynced: false,
            compacted: false,
            summaries: HashSet::new(),
            rewound: false,
            phone_drafts: false,
            failed: None,
            left: Vec::new(),
            writer,
            storage,
            _state: state,
        }
    }

    fn next_prompt(&mut self, by_tab: bool) -> String {
        self.typed += 1;
        let who = if by_tab { 'p' } else { 'q' };
        let text = format!("{who}{}", self.typed);
        self.prompts.push(Prompt {
            text: text.clone(),
            by_tab,
            items: Vec::new(),
            fate: None,
            told: false,
            awaits_cut: false,
        });
        text
    }

    pub(super) fn type_prompt(&mut self) {
        let text = self.next_prompt(true);
        let typed = QueuedMessage {
            text,
            images: Vec::new(),
        };
        if let SubmitOutcome::Started(actions) = self.tab.app.submit_prompt(typed) {
            self.dispatch(actions);
        }
    }

    fn type_command(&mut self, command: &str) {
        self.tab.app.input_box.set_input("");
        for typed in command.chars() {
            self.press(KeyCode::Char(typed));
        }
        self.press(KeyCode::Enter);
    }

    fn press(&mut self, code: KeyCode) {
        let actions = self.tab.app.update(Msg::Key(key(code)));
        self.dispatch(actions);
    }

    fn dispatch(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::SendMessage(input) => self.tab.send(*input),
                Action::CancelAgent { run_id } => {
                    self.note_cancel();
                    self.tab.cancel(run_id);
                }
                Action::Rewind(cursor) => self.tab.app.send_rewind(cursor),
                Action::Compact(extra) => self.tab.queue_compact(CompactTrigger::Manual(extra)),
                Action::NewSession => {
                    let history = self.tab.app.state.session.messages().to_vec();
                    self.tab.attach(history);
                }
                // The plugin host stops the work of a moved call.
                Action::CancelPluginTask { id, .. } => {
                    self.tab.session.mailbox().cancel_call(&id);
                }
                Action::CancelSubagent { tool_use_id } => {
                    self.tab.session.cancel_subagent(tool_use_id);
                }
                _ => {}
            }
        }
    }

    /// Esc stops the run on screen and all the user sent. The panel lets go of a
    /// prompt before its bubble shows, so that is not only what is in sight, and
    /// one behind a rewind does not go out again. Of other clients it stops what
    /// the host was handing to a run as well, for which the tab reads as working.
    fn note_cancel(&mut self) {
        let view = self.tab.app.told();
        let ended = view.root.runs.iter().filter(|it| it.ended.is_some());
        let ended: HashSet<&QueueItemId> = ended.flat_map(|it| it.cause.items()).collect();
        let sent = self.known.iter().chain(&self.handed);
        self.left_items
            .extend(sent.filter(|item| !ended.contains(item)).cloned());
        if let Some(open) = open_run(view) {
            self.left_runs.insert(open.run.clone());
            self.left_items.extend(open.cause.items().iter().cloned());
        }
        self.waiting.clear();
        self.stopped_runs.extend(self.left_runs.iter().cloned());
        self.stopped_items.extend(self.left_items.iter().cloned());
        let left = &self.left_items;
        for prompt in &mut self.prompts {
            if prompt.awaits_cut || prompt.items.iter().any(|item| left.contains(item)) {
                prompt.doom(Fate::Cut);
            }
        }
    }

    /// All sent so far may stop: a client cancelled all, or cut the session.
    fn note_stop(&mut self, fate: Fate) {
        for prompt in &mut self.prompts {
            self.stopped_items.extend(prompt.items.iter().cloned());
            prompt.doom(fate);
        }
        self.stopped_items.extend(self.known.iter().cloned());
        self.stopped_items.extend(self.phone_items.iter().cloned());
        self.stopped_runs
            .extend(open_run(self.tab.app.told()).map(|open| open.run.clone()));
    }

    pub(super) async fn take(&mut self, step: Step) {
        match step {
            Type => self.type_prompt(),
            TypeInPlanMode => {
                self.tab.app.set_mode(Mode::Plan);
                self.type_prompt();
                self.tab.app.set_mode(Mode::Build);
            }
            TypeCompact => self.type_command(COMPACT_COMMAND),
            Remove(nth) => {
                let queue = &mut self.tab.app.queue;
                let Some(at) = pick(nth, queue.panel_len()) else {
                    return;
                };
                let removed = self.tab.session.queue.panel_item(at);
                queue.remove(at);
                if let Some(item) = removed {
                    self.waiting.remove(&item);
                    self.doom(&item, Fate::Removed);
                    self.removed.insert(item);
                }
            }
            Cancel => {
                self.press(KeyCode::Esc);
                self.press(KeyCode::Esc);
                if self.tab.app.any_overlay_open() {
                    self.press(KeyCode::Esc);
                }
            }
            Rewind(nth) => self.rewind(nth),
            New => self.start_new().await,
            PhonePrompt | PhoneSteer => {
                let text = self.next_prompt(false);
                let input = PromptInput {
                    text,
                    images: Vec::new(),
                };
                let item = self.phone.send(if step == PhoneSteer {
                    Command::Steer { input }
                } else {
                    Command::Prompt { input }
                });
                let sent = self.prompts.last_mut().expect(NOT_JUST_TYPED);
                sent.items.push(item);
            }
            PhoneCompact => {
                let compact = Command::Compact { instructions: None };
                self.phone_items.push(self.phone.send(compact));
            }
            Draft => self.press(KeyCode::Char(DRAFT_KEY)),
            PhoneDraft => {
                self.phone_drafts = true;
                self.phone.send(Command::SetDraft {
                    text: PHONE_DRAFT.into(),
                    writers: None,
                });
            }
            PhoneCancelRun => {
                let open = open_run(self.phone.look().await).map(|open| open.run.clone());
                if let Some(run) = open {
                    self.stopped_runs.insert(run.clone());
                    self.phone.send(Command::Cancel {
                        target: CancelTarget::Run { run },
                    });
                }
            }
            PhoneCancelItem(nth) => {
                let Some(item) = self.phone_item(nth, true).await else {
                    return;
                };
                self.stopped_items.insert(item.clone());
                self.doom(&item, Fate::Dropped);
                self.phone.send(Command::Cancel {
                    target: CancelTarget::Item { item },
                });
            }
            PhoneCancelAll => {
                // It also stops the run of a wake, which no item of a prompt
                // names.
                let open = open_run(self.phone.look().await).map(|open| open.run.clone());
                self.stopped_runs.extend(open);
                let all = Command::Cancel {
                    target: CancelTarget::All,
                };
                self.phone.stop(all, Fate::Dropped);
            }
            PhoneRemove(nth) => {
                let Some(item) = self.phone_item(nth, false).await else {
                    return;
                };
                self.doom(&item, Fate::Dropped);
                self.phone.send(Command::QueueRemove { item });
            }
            PhoneMove(nth) => {
                let Some(item) = self.phone_item(nth, false).await else {
                    return;
                };
                let first = self.phone.view.queue.first().map(|it| it.id.clone());
                let before = first.filter(|first| *first != item);
                self.phone.send(Command::QueueMove { item, before });
            }
            PhoneRewind(nth) => {
                let prompts: Vec<MessageId> = self
                    .phone
                    .look()
                    .await
                    .root
                    .transcript
                    .iter()
                    .filter(|told| is_prompt(&told.message))
                    .map(|told| told.id.clone())
                    .collect();
                let Some(at) = pick(nth, prompts.len()) else {
                    return;
                };
                self.rewound = true;
                let to = Cursor {
                    message: prompts[at].clone(),
                    side: CursorSide::Before,
                };
                self.phone.stop(Command::Rewind { to }, Fate::Rewound);
            }
            Say => {
                self.script.say();
            }
            Finish => {
                self.script.end(None);
            }
            Call => {
                self.script.end(Some(Work::Held));
            }
            CallInBackground => {
                self.script.end(Some(Work::Moved));
            }
            Fail => {
                self.script.fail(AgentError::Tool {
                    tool: TOOL.into(),
                    message: REFUSED.into(),
                });
            }
            Overload => {
                self.script.fail(AgentError::Api {
                    status: OVERLOADED,
                    message: REFUSED.into(),
                    retry_after: None,
                    retry_refused: false,
                    uncapped: false,
                });
            }
            EndWork(nth) => {
                end_work(nth);
            }
            Wait => {
                sleep(A_WHILE).await;
                // A client binds its dropped stream again within the grace.
                self.phone.look().await;
            }
            Run(turns) => {
                for _ in 0..turns {
                    yield_now().await;
                }
            }
            RunAll => sleep(A_TICK).await,
            Hear => {
                self.hear();
            }
            Tap => {
                self.tap();
            }
            HearAll => {
                while self.tap() || self.hear() {}
                self.pass();
            }
            Pass => self.pass(),
        }
    }

    /// What of the queue, or of the run it went to, another client picks.
    async fn phone_item(&mut self, nth: u8, running: bool) -> Option<QueueItemId> {
        let view = self.phone.look().await;
        let open = open_run(view).filter(|_| running);
        let ran = open.into_iter().flat_map(|open| open.cause.items());
        let queued = view.queue.iter().map(|queued| &queued.id);
        let items: Vec<&QueueItemId> = queued.chain(ran).collect();
        pick(nth, items.len()).map(|at| items[at].clone())
    }

    fn doom(&mut self, item: &QueueItemId, fate: Fate) {
        let mut prompts = self.prompts.iter_mut();
        if let Some(prompt) = prompts.find(|prompt| prompt.items.contains(item)) {
            prompt.doom(fate);
        }
    }

    fn rewind(&mut self, nth: u8) {
        let app = &mut self.tab.app;
        let Some(entry) = rewind_entry(app.state.session.messages(), nth) else {
            return;
        };
        let actions = app.rewind_to(entry);
        if actions.is_empty() {
            return;
        }
        // What the tab knows to run, or is about to.
        self.stopped_items.extend(self.known.iter().cloned());
        self.stopped_items.extend(self.phone_items.iter().cloned());
        self.stopped_runs
            .extend(open_run(self.tab.app.told()).map(|open| open.run.clone()));
        self.dispatch(actions);
        self.rewound = true;
        // What is on screen goes, and what waits in the panel runs after it.
        let shown = chat_words(&mut self.tab.app);
        for prompt in &mut self.prompts {
            self.stopped_items.extend(prompt.items.iter().cloned());
            if !prompt.by_tab || shown.contains(&prompt.text) {
                self.removed.extend(prompt.items.iter().cloned());
                prompt.doom(Fate::Rewound);
            } else {
                prompt.awaits_cut = true;
            }
        }
    }

    /// The session before ends with its work, as the plugin host stops it.
    async fn start_new(&mut self) {
        let before = self.tab.session.mailbox().clone();
        let history = Arc::clone(&self.tab.session.history);
        let plan = self.tab.app.kept().plan;
        self.type_command(NEW_COMMAND);
        let id = self.tab.app.state.session.id;
        if id == before.session_id() {
            self.failed = Some(STILL_THE_OLD_SESSION.into());
            return;
        }
        for call in before.outstanding_receipts() {
            before.cancel_call(&call);
        }
        // Plugins heard the session end, and any turn with it.
        while self.plugins.try_recv_autocmd().is_some() {}
        self.in_turn = false;
        self.turns = 0;
        let sent = self.prompts.iter();
        let kept = sent.filter(|it| it.by_tab && it.fate.is_none() && !it.told);
        self.left.push(Left {
            id: before.session_id(),
            prompts: kept.map(|it| it.text.clone()).collect(),
            said: mem::take(&mut self.said),
            history,
            heard: None,
        });
        self.stale
            .extend(self.said_in.drain().map(|(word, _)| word));
        self.stale
            .extend(self.prompts.drain(..).map(|prompt| prompt.text));
        self.stale.extend(self.script.words());
        self.waiting.clear();
        self.handed.clear();
        self.committed.clear();
        self.said_in.clear();
        self.undrained = false;
        self.compacted = false;
        self.rewound = false;
        let host = Arc::clone(&self.phone.host);
        let phone = Phone::attach(&host, SessionId(id.to_string())).await;
        let left = mem::replace(&mut self.phone, phone);
        if let Some(session) = self.left.last_mut().filter(|_| self.feed == Feed::Kept) {
            session.heard = Some((left, plan));
        }
    }

    /// Whether a session has `draft` as the tab left it.
    pub(super) fn is_tabs_draft(&self, draft: &str, of_tab: &str) -> bool {
        draft == of_tab || (self.phone_drafts && draft == PHONE_DRAFT)
    }

    /// `false` once the agent has nothing more to tell the tab.
    pub(super) fn tap(&mut self) -> bool {
        let Ok(envelope) = try_recv(&mut self.tab.session.agent_rx) else {
            return false;
        };
        match &envelope.event {
            AgentEvent::CompactionDone { summary, .. } => {
                self.compacted = true;
                self.summaries.extend(words_of(summary));
            }
            AgentEvent::AutoCompacting { .. } => self.compacted = true,
            _ => {}
        }
        trace(format!(
            "  tapped of run {}: {:?}",
            envelope.run_id, envelope.event
        ));
        self.tab.app.record(envelope);
        true
    }

    /// `false` once the host has nothing more to tell the tab.
    pub(super) fn hear(&mut self) -> bool {
        let Ok(update) = try_recv(&mut self.tab.session.host_rx) else {
            return false;
        };
        trace(format!("  told {}", outline(&update)));
        let before = chat_words(&mut self.tab.app);
        let listed = self.tab.app.told().queue.iter();
        let listed: Vec<QueueItemId> = listed.map(|it| it.id.clone()).collect();
        let redraws = matches!(
            update,
            HostUpdate::Resync(_) | HostUpdate::CutElsewhere | HostUpdate::Rewound { .. }
        );
        let drains = matches!(update, HostUpdate::Drained { .. });
        let mut dropped = None;
        if matches!(
            update,
            HostUpdate::Rewound { .. } | HostUpdate::RewindSkipped { .. }
        ) {
            for prompt in &mut self.prompts {
                prompt.awaits_cut = false;
            }
        }
        match &update {
            HostUpdate::Session(told) if told.event.origin.is_none() => match &told.event.event {
                SessionEvent::RunEnded { .. } => self.undrained = true,
                SessionEvent::ItemDropped { item, .. } => dropped = Some(item.clone()),
                _ => {}
            },
            HostUpdate::Resync(resync) if !resync.attached => {
                self.resynced = true;
                let view = &resync.view;
                let open = open_run(view).map(|open| open.cause.items());
                self.waiting.retain(|item| {
                    view.queue.iter().any(|queued| queued.id == *item)
                        || open.is_some_and(|items| items.contains(item))
                });
            }
            HostUpdate::ItemGone { item, .. } => dropped = Some(item.clone()),
            _ => {}
        }
        let said = match &update {
            HostUpdate::Session(told) if told.event.origin.is_none() => match &told.event.event {
                SessionEvent::MessageChunk { delta, .. } => words_of(delta).collect(),
                SessionEvent::MessageCommitted(told) => message_words(&told.message),
                SessionEvent::ToolCall { call } => vec![call.id.0.clone()],
                _ => Words::new(),
            },
            _ => Words::new(),
        };
        let flashed = self.tab.app.flash_text().map(str::to_owned);
        let actions = self.tab.follow(update);
        self.dispatch(actions);

        let view = self.tab.app.told();
        if drains {
            if let Some(open) = open_run(view) {
                self.fail(format!(
                    "the tab heard the queue drained in run {:?}",
                    open.run
                ));
            } else if view.queue.iter().any(|it| !self.is_let_go(&it.id)) {
                self.fail(DRAINED_WITH_PROMPTS.into());
            } else if !self.undrained && !self.resynced {
                self.fail(DRAINED_TWICE.into());
            }
            self.undrained = false;
        }
        let view = self.tab.app.told();
        let open = view.root.runs.last().cloned();
        if let Some(open) = &open {
            let items = open.cause.items();
            // The run of another client's prompt still shows, cut.
            let is_own = items.iter().any(|item| self.known.contains(item));
            if is_own && items.iter().all(|item| self.left_items.contains(item)) {
                self.left_runs.insert(open.run.clone());
            }
        }
        let view = self.tab.app.told();
        self.handed.extend(listed);
        self.handed
            .retain(|item| !view.queue.iter().any(|queued| queued.id == *item));
        for record in &view.root.runs {
            for item in record.cause.items() {
                self.handed.remove(item);
                if record.ended.is_some() {
                    self.waiting.remove(item);
                }
            }
        }
        if let Some(item) = dropped {
            self.waiting.remove(&item);
            self.handed.remove(&item);
            let flash = self.tab.app.flash_text().map(str::to_owned);
            let mut prompts = self.prompts.iter_mut();
            if let Some(prompt) = prompts.find(|prompt| prompt.items.contains(&item)) {
                prompt.told |=
                    flash != flashed && flash.is_some_and(|it| it.contains(&prompt.text));
            }
        }
        let now = chat_words(&mut self.tab.app);
        if let Some(open) = open {
            for word in said {
                self.said_in.entry(word).or_insert_with(|| open.run.clone());
            }
            let is_left = self.left_runs.contains(&open.run);
            let mut new = now.iter().filter(|word| !before.contains(word));
            if let Some(word) = new.find(|word| is_left && !redraws && word.starts_with(['r', 'c']))
            {
                self.fail(format!("{word} shows, though the user cut its run"));
            }
        }
        true
    }

    /// Whether the user cancelled or removed it, so its end is no news.
    fn is_let_go(&self, item: &QueueItemId) -> bool {
        self.left_items.contains(item) || self.removed.contains(item)
    }

    fn fail(&mut self, why: String) {
        self.failed.get_or_insert(why);
    }

    /// What the event loop does after it drained its channels.
    pub(super) fn pass(&mut self) {
        let due = mem::take(&mut self.tab.app.pending_actions);
        self.dispatch(due);
        if let Some(actions) = self.tab.wake() {
            self.dispatch(actions);
        }
        let status = SessionStatus::of(&self.tab.app);
        let _ = self.tab.notifications.reconcile(&status);
        self.tab.app.checkpoint();
        self.tab.app.sync_host();
    }

    /// The items the tab sent since the last look, by prompt.
    pub(super) fn note_sent(&mut self) {
        for (item, text, is_own) in self.tab.app.queue.in_flight() {
            if !is_own || !self.known.insert(item.clone()) {
                continue;
            }
            let mut others = self.prompts.iter().filter(|prompt| !prompt.by_tab);
            if others.any(|prompt| prompt.items.contains(item)) {
                self.failed.get_or_insert(TAKEN_FOR_ITS_OWN.into());
            }
            self.waiting.insert(item.clone());
            let mut prompts = self.prompts.iter_mut();
            if let Some(prompt) = prompts.find(|it| it.by_tab && Some(it.text.as_str()) == text) {
                prompt.items.push(item.clone());
                prompt.awaits_cut = false;
            }
        }
        for (fate, sent) in mem::take(&mut self.phone.stopping) {
            self.note_stop(fate);
            if !sent.is_finished() {
                self.phone.stopping.push((fate, sent));
            }
        }
    }
}

impl Prompt {
    /// What the user did counts over what another client did.
    fn doom(&mut self, fate: Fate) {
        if fate != Fate::Dropped || self.fate.is_none() {
            self.fate = Some(fate);
        }
    }

    /// Whoever sent it had it dropped, or cut the session.
    pub(super) fn is_known(&self) -> bool {
        match self.fate {
            Some(Fate::Removed | Fate::Cut | Fate::Rewound) => true,
            Some(Fate::Dropped) => !self.by_tab,
            None => false,
        }
    }
}

fn is_prompt(message: &Message) -> bool {
    message.role == Role::User && !message.is_from_host() && message.user_text().is_some()
}

/// What the rewind picker hands the tab for its `nth` prompt.
fn rewind_entry(messages: &[Message], nth: u8) -> Option<RewindEntry> {
    let prompts = messages.iter().filter(|message| is_prompt(message)).count();
    let at = pick(nth, prompts)?;
    let mut picker = RewindPicker::new();
    picker.open(messages, &[]).ok()?;
    for _ in 0..at {
        picker.handle_key(key(KeyCode::Down));
    }
    match picker.handle_key(key(KeyCode::Enter)) {
        RewindPickerAction::Select(entry) => Some(entry),
        _ => None,
    }
}
