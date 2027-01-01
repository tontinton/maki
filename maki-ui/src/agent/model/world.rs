//! The tab, its host and a second client, and what each step does to them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::future::ready;
use std::mem;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::KeyCode;
use futures::{FutureExt, StreamExt};
use maki_agent::channel::try_recv;
use maki_agent::tools::{ToolRegistry, ToolSource};
use maki_agent::{AgentEvent, Envelope, RunTracker, SharedMessages, SteerKind};
use maki_config::{Effect, PermissionRule, ToolKey};
use maki_lua::BuiltinAction;
use maki_lua::agent_autocmd::host_event_for;
use maki_lua::test_support::RequestProbe;
use maki_protocol::{
    CancelTarget, ClientInfo, ClientKind, Command, CommandKey, CommittedMessage, Cursor,
    CursorSide, MessageId, PermissionRule as ToldRule, PlanFile, PromptInput, QueueItemId,
    ResumePoint, RuleEffect, RuleLayer, RunCause, RunId, RunRecord, Seq, Sequenced, SessionApi,
    SessionEvent, SessionId, SessionView, SubscribeRequest, Subscriber, Subscription,
    SubscriptionId, ToolCallId,
};
use maki_providers::{AgentError, ContentBlock, Message, Role};
use maki_server::persist::rules_to_stored;
use maki_server::testing::sessions::{
    Censor, Checked, WORK, Work, end_work, ensure, hosts_fall_behind, hosts_go_on, next_name, pick,
    queue_fault, restart, trace, work_as_plugins_do, work_ignores_stops,
};
use maki_server::{AttachingHost, LocalHost};
use maki_storage::id::MakiId;
use maki_storage::paths::canonicalize_clean;
use maki_storage::sessions::StoredMode;
use serde_json::Value;
use tokio::task::{JoinHandle, yield_now};
use tokio::time::sleep;

use super::Step::{
    Allow, Behind, BlockDisk, Call, Cancel, Cd, Censors, Crash, Deafen, Draft, EndWork, Fail,
    Finish, ForgetTask, Form, Goads, Hear, HearAll, HungReload, Load, New, Overload, Pass,
    PhoneCancelAll, PhoneCancelItem, PhoneCancelRun, PhoneCompact, PhoneDraft, PhonePrompt,
    PhoneRemove, PhoneRewind, PhoneSteer, PickThinking, Ponders, Reload, Remove, Rename, Rest,
    Rewind, Run, RunAll, Say, ShowPlan, Tap, Type, TypeCompact, TypeInPlanMode, UnblockDisk, Wait,
};
use super::disk::Disk;
use super::overheard::Overheard;
use super::process::{End, open_tab};
use super::script::Script;
use super::stored::Wanted;
use super::{Feed, Step, TRACE_VAR, outline};
use crate::OpenSession;
use crate::agent::shared_queue::mint_key;
use crate::agent::{DRAFT_GAP, HostUpdate, tui_subscriber};
use crate::app::tests::open_pack_review;
use crate::app::{App, Mode, Msg, QueuedMessage, SubmitOutcome};
use crate::components::permissions_picker::PermissionsPickerAction;
use crate::components::rewind_picker::{RewindEntry, RewindPicker, RewindPickerAction};
use crate::components::{Action, DisplayRole, key, test_model};
use crate::event_loop::{SessionStatus, SessionTab};

pub(super) const CWD: &str = "/tmp";
/// How the text of each prompt of the user starts.
pub(super) const OWN_PROMPT: char = 'p';
const PHONE: &str = "phone";
const COMPACT_COMMAND: &str = "/compact";
const CD_COMMAND: &str = "/cd";
pub(super) const DRAFT_KEY: char = 'd';
pub(super) const TITLE: &str = "title-";
const RULE: &str = "rule";
const PLAN: &str = "plan-";
const LEVELS: [&str; 3] = ["off", "low", "high"];
const PHONE_DRAFT: &str = "typed on the phone";
const REFUSED: &str = "the model refused";
const OVERLOADED: u16 = 529;
const PHONE_CUT_OFF: &str = "the host takes no second client";
const NOT_JUST_TYPED: &str = "the phone sends the prompt it just typed";
const DRAINED_WITH_PROMPTS: &str = "the tab heard the queue drained with prompts in it";
const DRAINED_TWICE: &str = "the tab heard the queue drained twice";
const TAKEN_FOR_ITS_OWN: &str = "the tab takes another client's prompt for its own";
const GOADED_LATE: &str = "a plugin asks for a run, and the tab is behind the turn end it heard";
const NOT_STARTED: &str = "nothing is at work, and the prompt of a plugin starts no run";
pub(super) const IDLE_AHEAD_OF_A_WAKE: &str = "the tab read as idle ahead of the run of a result";
const IDLE_AT_WORK: &str = "a pass reads as idle, and the host has a run or a result that waits";
pub(super) const WOKEN_UNDER_A_HOLD: &str = "a held wake ran";
pub(super) const NEVER_WOKEN: &str = "the result starts no run";
#[cfg(unix)]
const LINK: &str = "link";
const NO_FOLDER: &str = "the test makes the folder it moves to";

/// Longer than a frame, a retry's backoff and any wait of a session's end.
/// The clock is paused, so it passes once nothing else is left to do.
pub(super) const A_WHILE: Duration = Duration::from_secs(60);
pub(super) const A_TICK: Duration = Duration::from_millis(1);

/// How often the world may come to rest and find more to do.
pub(super) const MAX_ROUNDS: usize = 200;

/// An autocmd by its name and data.
pub(super) type Fired = (String, Value);

/// A plugin that sends a prompt as a turn ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Goad {
    Off,
    /// It waits for the end of a turn.
    Armed,
    /// It heard one, and its prompt is on its way.
    Sent,
}

/// A host the phone reaches in this process.
pub(super) trait Reachable: Send + Sync + 'static {
    fn api(&self) -> &LocalHost;
}

impl Reachable for AttachingHost {
    fn api(&self) -> &LocalHost {
        self.api()
    }
}

impl Reachable for LocalHost {
    fn api(&self) -> &LocalHost {
        self
    }
}

/// Another client of the tab's session. It sends without waiting for the
/// host's answer, so its commands interleave with the tab's.
pub(super) struct Phone<H = AttachingHost> {
    pub(super) host: Arc<H>,
    session: SessionId,
    subscription: Subscription,
    pub(super) view: SessionView,
    /// A cancel of all or a rewind the host has yet to answer. It hits what is
    /// there once it lands.
    pub(super) stopping: Vec<(Fate, JoinHandle<()>)>,
    /// The same for a cancel of one run or item.
    cancelling: Vec<JoinHandle<()>>,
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

impl<H: Reachable> Phone<H> {
    pub(super) async fn attach(host: &Arc<H>, session: SessionId) -> Self {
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
            cancelling: Vec::new(),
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
    pub(super) fn send(&self, command: Command) -> QueueItemId {
        QueueItemId(self.post(command).0.0)
    }

    pub(super) fn stop(&mut self, command: Command, fate: Fate) {
        let (_, sent) = self.post(command);
        self.stopping.push((fate, sent));
    }

    pub(super) fn cancel(&mut self, target: CancelTarget) {
        let (_, sent) = self.post(Command::Cancel { target });
        self.cancelling.push(sent);
    }

    /// Whether a run may yet be cut by what it sent.
    fn is_cutting(&self) -> bool {
        let stopping = self.stopping.iter().map(|(_, sent)| sent);
        let mut sent = stopping.chain(&self.cancelling);
        sent.any(|sent| !sent.is_finished())
    }

    /// What a client that attaches now is told of the session so far, from `resume` on.
    async fn told(&self, resume: Option<ResumePoint>) -> Vec<Sequenced> {
        let request = SubscribeRequest {
            resume,
            ..phone_request(&self.session, None)
        };
        let fresh = self.host.api().subscribe(request).await;
        let fresh = fresh.expect(PHONE_CUT_OFF);
        let is_news = |told: &Sequenced| ready(!matches!(told.event, SessionEvent::ReplayComplete));
        let told = fresh.events.take_while(is_news).collect().await;
        let _ = self.host.api().detach(&fresh.id).await;
        told
    }

    /// The session as a client that attaches now is told it.
    pub(super) async fn fold(&self) -> SessionView {
        let mut view = SessionView::default();
        for told in self.told(None).await {
            view.apply(&told);
        }
        view
    }

    /// Every draft the session had since its host opened it.
    pub(super) async fn drafts(&self) -> Vec<String> {
        let opened = ResumePoint {
            epoch: self.subscription.epoch.clone(),
            seq: Seq(0),
        };
        let told = self.told(Some(opened)).await.into_iter();
        let drafts = told.filter_map(|told| match told.event {
            SessionEvent::Draft { text, .. } => Some(text),
            _ => None,
        });
        drafts.collect()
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
    /// A plugin did, as a run took it.
    Censored,
}

pub(super) struct Prompt {
    pub(super) text: String,
    pub(super) by_tab: bool,
    /// Every item it went out under. A rewind sends it again.
    pub(super) items: Vec<QueueItemId>,
    pub(super) fate: Option<Fate>,
    /// Another client dropped it, whatever the user did since.
    pub(super) was_dropped: bool,
    /// The tab said what became of it.
    pub(super) told: bool,
    /// It waited as the user asked for a rewind, so it goes out again if a run
    /// took it before the cut.
    pub(super) awaits_cut: bool,
}

/// What of the chat the test knows: the prompts, the words of the replies and
/// the calls, in order.
pub(super) type Words = Vec<String>;

/// Whether it is a prompt, a word of a reply or a call.
fn is_followed(word: &str) -> bool {
    word.starts_with([OWN_PROMPT, 'q', 'r', 'c'])
        && word[1..].starts_with(|it: char| it.is_ascii_digit())
}

pub(super) fn words_of(text: &str) -> impl Iterator<Item = String> {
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

/// A session the tab let go of, for `/new`, a load or the end of the process.
pub(super) struct Left {
    pub(super) id: MakiId,
    /// What the user sent there and nobody took back.
    pub(super) prompts: Vec<String>,
    /// What he removed or cut.
    pub(super) taken_back: HashSet<String>,
    /// What was in its transcript until then.
    pub(super) said: HashSet<String>,
    /// Its transcript, which its host brings to an end.
    pub(super) history: SharedMessages,
    /// The other client, which hears it to its end. `None` if its stream may drop.
    pub(super) heard: Option<Phone>,
    pub(super) plan: Option<PlanFile>,
    /// See [`World::has_planned`].
    pub(super) has_planned: bool,
    pub(super) wanted: Wanted,
    pub(super) draft: String,
    /// See [`World::rested`].
    pub(super) rested: (usize, usize),
    /// Its file as the tab opened it.
    pub(super) opened: Option<Vec<u8>>,
    /// Nothing happened until the tab left.
    pub(super) is_untouched: bool,
    pub(super) is_reordered: bool,
    /// Its file as the process of the tab ended, with `None` for none.
    pub(super) sealed: Option<Option<Vec<u8>>>,
}

pub(super) struct World {
    pub(super) feed: Feed,
    pub(super) tail: u32,
    pub(super) disk: Disk,
    /// Those of the processes that crashed, whose writers may still run.
    pub(super) graves: Vec<Disk>,
    pub(super) tab: SessionTab,
    pub(super) script: Script,
    pub(super) censor: Censor,
    pub(super) phone: Phone,
    pub(super) plugins: RequestProbe,
    /// Whether plugins heard a turn start and not yet end.
    pub(super) in_turn: bool,
    /// How many turns of the session they heard end.
    pub(super) turns: usize,
    /// What they heard and what the agent said to them, short of what both have.
    pub(super) heard: VecDeque<Fired>,
    pub(super) spoken: VecDeque<Fired>,
    pub(super) runs: RunTracker,
    pub(super) goad: Goad,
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
    pub(super) phone_drafts: bool,
    /// Another client changed the order of the queue.
    pub(super) is_reordered: bool,
    pub(super) failed: Option<String>,
    pub(super) left: Vec<Left>,
    pub(super) overheard: Overheard,
    /// What the user said last of the session.
    pub(super) wanted: Wanted,
    /// Its file as the tab opened it.
    pub(super) opened: Option<Vec<u8>>,
    /// Somebody did something to it since, or what it waited for goes on by itself.
    pub(super) is_touched: bool,
    /// The session opens with more than its file has.
    pub(super) is_ahead: bool,
    /// How much it had said at the last rest, see [`Overheard::moments`].
    pub(super) rested: (usize, usize),
    /// The tab read as idle since it last knew of a run or a task.
    pub(super) has_rested: bool,
    /// The user stopped the run a result was about to start, and no other result waits
    /// since. The host may have started it by then.
    pub(super) left_wake: bool,
    /// Its host heard that the user is at a form.
    pub(super) is_held: bool,
    /// The user was in plan mode since the tab took the session. Its host hears of the file, and
    /// offers the plan, ahead of the tab.
    pub(super) has_planned: bool,
    /// The work of its calls ignores every stop.
    pub(super) is_deaf: bool,
    /// An agent of a process before had a host that hung, and went on.
    pub(super) was_hung: bool,
}

impl World {
    pub(super) async fn new(feed: Feed, tail: u32) -> Self {
        restart(TRACE_VAR);
        work_as_plugins_do();
        env::set_current_dir(CWD).expect(NO_FOLDER);
        let source = ToolSource {
            plugin: Arc::from(WORK),
        };
        let _ = ToolRegistry::global().register(Arc::new(Work), source);
        let disk = Disk::new();
        let host = disk.host(feed, tail);
        let script = Script::default();
        let censor = Censor::default();
        ToolRegistry::global().set_agent_hook(censor.clone());
        let open = OpenSession::fresh(&test_model().spec(), CWD, &disk.storage);
        let id = open.session.id;
        let (tab, plugins) = open_tab(&disk, &host, &script, open);
        let phone = Phone::attach(&host, SessionId(id.to_string())).await;
        sleep(A_TICK).await;
        let wanted = Wanted::of(&tab.app.state.session);
        let mut world = Self {
            feed,
            tail,
            disk,
            graves: Vec::new(),
            tab,
            script,
            censor,
            phone,
            plugins,
            in_turn: false,
            turns: 0,
            heard: VecDeque::new(),
            spoken: VecDeque::new(),
            runs: RunTracker::default(),
            goad: Goad::Off,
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
            stale: HashSet::new(),
            undrained: false,
            resynced: false,
            compacted: false,
            summaries: HashSet::new(),
            rewound: false,
            phone_drafts: false,
            is_reordered: false,
            failed: None,
            left: Vec::new(),
            overheard: Overheard::default(),
            wanted,
            opened: None,
            is_touched: false,
            is_ahead: false,
            rested: (1, 1),
            has_rested: false,
            left_wake: false,
            is_held: false,
            has_planned: false,
            is_deaf: false,
            was_hung: false,
        };
        world.take_story();
        world
    }

    fn next_prompt(&mut self, by_tab: bool) -> String {
        self.typed += 1;
        let who = if by_tab { OWN_PROMPT } else { 'q' };
        let text = format!("{who}{}", self.typed);
        self.prompts.push(Prompt::sent(text.clone(), by_tab));
        text
    }

    /// Whether that started a run.
    pub(super) fn type_prompt(&mut self) -> bool {
        self.is_touched = true;
        let text = self.next_prompt(true);
        let typed = QueuedMessage {
            text,
            images: Vec::new(),
        };
        let SubmitOutcome::Started(actions) = self.tab.app.submit_prompt(typed) else {
            return false;
        };
        self.dispatch(actions);
        true
    }

    pub(super) fn type_command(&mut self, command: &str) {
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
                Action::SendMessage(message) => self.tab.send(message),
                Action::CancelAgent { run_id } => {
                    self.note_cancel();
                    self.tab.cancel(run_id);
                }
                Action::Rewind(cursor) => self.tab.app.send_rewind(cursor),
                Action::Compact(extra) => self.tab.queue_compact(extra),
                Action::OpenElsewhere { .. } => {
                    let open = self.tab.app.apply_new_session();
                    self.tab.attach(open, None);
                }
                // The plugin host stops the work of a moved call.
                Action::StopTask(call) => {
                    self.tab.session().mailbox().cancel_call(&call.0);
                }
                Action::CancelSubagent { tool_use_id } => {
                    self.tab.session().queue.cancel_subagent(tool_use_id);
                }
                _ => {}
            }
        }
    }

    /// Esc stops the run on screen and all the user sent. The panel lets go of a
    /// prompt before its bubble shows, so that is not only what is in sight, and
    /// one behind a rewind does not go out again.
    fn note_cancel(&mut self) {
        let view = self.tab.app.told();
        let ended = view.root.runs.iter().filter(|it| it.ended.is_some());
        let ended: HashSet<&QueueItemId> = ended.flat_map(|it| it.cause.items()).collect();
        let sent = self.known.iter();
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

    pub(super) async fn take(&mut self, step: Step) -> Checked {
        self.is_touched |= step.is_of_a_client();
        self.is_held &= self.tab.app.awaiting_input();
        if step.is_typed() {
            self.tab.app.close_all_overlays();
        }
        if step.needs_a_host() {
            hosts_go_on();
        }
        if step.needs_an_answer() {
            self.censor.decide();
        }
        match step {
            Type => {
                self.type_prompt();
            }
            TypeInPlanMode => {
                self.has_planned = true;
                self.tab.app.set_mode(Mode::Plan);
                self.type_prompt();
                self.tab.app.set_mode(Mode::Build);
                self.wanted.mode = Some(StoredMode::Build);
            }
            TypeCompact => self.type_command(COMPACT_COMMAND),
            Remove(nth) => {
                let own = self.tab.session().queue.own_panel();
                let Some(at) = pick(nth, own.len()) else {
                    return Ok(());
                };
                let item = &own[at];
                self.tab.app.queue.remove(item);
                self.waiting.remove(item);
                self.doom(item, Fate::Removed);
                self.removed.insert(item.clone());
            }
            Cancel => {
                let was_due = self.tab.app.told().wakes;
                self.press(KeyCode::Esc);
                self.press(KeyCode::Esc);
                if was_due && !self.tab.app.told().wakes {
                    // Nobody can name that run, so all goes that the host has by then.
                    self.left_wake = true;
                    self.note_stop(Fate::Dropped);
                }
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
            Load(nth) => self.load(nth).await?,
            Reload => self.reload(End::InTime).await?,
            HungReload => self.reload(End::Hung).await?,
            Crash(cut) => self.crash(cut).await?,
            BlockDisk => self.disk.block(self.tab.app.state.session.id),
            UnblockDisk => self.disk.unblock(),
            Draft => self.press(KeyCode::Char(DRAFT_KEY)),
            Form if self.tab.app.any_overlay_open() => self.tab.app.close_all_overlays(),
            Form => open_pack_review(&mut self.tab.app),
            Rename => {
                let title = format!("{TITLE}{}", next_name());
                self.wanted.title = Some(title.clone());
                self.tab.app.set_title(title);
            }
            Allow(nth) => self.toggle_rule(nth).await,
            Behind => hosts_fall_behind(),
            Censors => self.censor.arm(),
            Ponders if self.phone.is_cutting() => {}
            Ponders => self.censor.slow_down(),
            Goads if self.goad == Goad::Off => self.goad = Goad::Armed,
            Goads => {}
            Deafen => {
                self.is_deaf = true;
                work_ignores_stops(true);
            }
            Cd(nth) => {
                let named = self.disk.state.path().join(format!("folder-{nth}"));
                fs::create_dir_all(&named).expect(NO_FOLDER);
                // All keep the folder itself, whatever link it is named by.
                let folder = canonicalize_clean(&named);
                #[cfg(unix)]
                let named = {
                    let link = named.with_extension(LINK);
                    let _ = symlink(&folder, &link);
                    link
                };
                self.type_command(&format!("{CD_COMMAND} {}", named.display()));
                self.wanted.cwd = folder.to_string_lossy().into_owned();
            }
            ShowPlan => self.show_plan(),
            ForgetTask(nth) => {
                let app = &self.tab.app;
                let told = app.told();
                let calls = app
                    .task_states()
                    .map(|task| ToolCallId(task.id.to_string()));
                // The host refuses one that still runs.
                let calls: Vec<_> = calls.filter(|call| !told.runs_task(call, None)).collect();
                if let Some(at) = pick(nth, calls.len()) {
                    let call = calls[at].clone();
                    self.overheard.deleted(app.state.session.id, &call.0);
                    self.phone.send(Command::TaskForget { call, part: None });
                }
            }
            PickThinking(nth) => {
                let level = LEVELS[usize::from(nth) % LEVELS.len()];
                let picked = self.tab.app.pick_thinking(level)?;
                self.wanted.level = Some(picked.into());
            }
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
                    self.phone.cancel(CancelTarget::Run { run });
                }
            }
            PhoneCancelItem(nth) => {
                let Some(item) = self.phone_item(nth, true).await else {
                    return Ok(());
                };
                self.stopped_items.insert(item.clone());
                self.doom(&item, Fate::Dropped);
                self.phone.cancel(CancelTarget::Item { item });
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
                    return Ok(());
                };
                self.doom(&item, Fate::Dropped);
                self.phone.send(Command::QueueRemove { item });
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
                    return Ok(());
                };
                self.rewound = true;
                let to = Cursor {
                    message: prompts[at].clone(),
                    side: CursorSide::Before,
                };
                self.overheard.rewind_asked(self.tab.app.state.session.id);
                self.phone.stop(Command::Rewind { to }, Fate::Rewound);
            }
            Say => {
                self.script.say();
            }
            Finish => {
                self.script.end(None);
            }
            Call(kind) => {
                self.script.end(Some(kind));
            }
            Fail => {
                self.script.fail(AgentError::Tool {
                    tool: WORK.into(),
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
            Rest => self.rest().await?,
        }
        Ok(())
    }

    /// The user has a plan in the file offered, and goes back to build mode.
    fn show_plan(&mut self) {
        self.has_planned = true;
        let app = &mut self.tab.app;
        app.set_mode(Mode::Plan);
        if let Some(path) = app.state.plan.path() {
            let _ = fs::write(path, format!("{PLAN}{}", next_name()));
        }
        app.run_builtin(BuiltinAction::PlanToggle);
        app.set_mode(Mode::Build);
        self.wanted.mode = Some(StoredMode::Build);
    }

    /// The user allows a tool for the session, or takes that back in the picker and sees
    /// it go.
    async fn toggle_rule(&mut self, nth: u8) {
        let rule = PermissionRule {
            tool: ToolKey::native(&format!("{RULE}{nth}")),
            scope: None,
            effect: Effect::Allow,
        };
        let app = &mut self.tab.app;
        if app.permissions.session_rules_snapshot().contains(&rule) {
            let told = ToldRule {
                layer: RuleLayer::Session,
                tool: rule.tool.to_string(),
                scope: None,
                effect: RuleEffect::Allow,
            };
            app.handle_permissions_action(PermissionsPickerAction::Delete(told));
            for _ in 0..MAX_ROUNDS {
                if !app.permissions.session_rules_snapshot().contains(&rule) {
                    break;
                }
                yield_now().await;
            }
        } else {
            app.permissions.add_session_rule(rule);
            // The answer to an ask reaches the host as a command.
            self.phone.send(Command::Cancel {
                target: CancelTarget::Item {
                    item: QueueItemId(RULE.into()),
                },
            });
        }
        let rules = self.tab.app.permissions.session_rules_snapshot();
        self.wanted.rules = rules_to_stored(&rules);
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
        let Some(entry) = rewind_entry(app.told(), nth) else {
            return;
        };
        let actions = app.rewind_to(entry);
        if actions.is_empty() {
            return;
        }
        self.overheard.rewind_asked(self.tab.app.state.session.id);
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
            // One a summary stands for goes with that, or stays with it.
            let is_there = shown.contains(&prompt.text) || self.said.contains(&prompt.text);
            if !prompt.by_tab || is_there {
                self.removed.extend(prompt.items.iter().cloned());
                prompt.doom(Fate::Rewound);
            } else {
                prompt.awaits_cut = true;
            }
        }
    }

    /// Runs on until nothing is left to do but what a step moves.
    async fn rest(&mut self) -> Checked {
        let mut rested = 0;
        while rested < 2 {
            rested = match self.catch_up(DRAFT_GAP).await? {
                true => 0,
                false => rested + 1,
            };
        }
        let app = &self.tab.app;
        self.is_held = app.awaiting_input();
        // A cut that waits for work which ignores its stop holds the wake too.
        let is_put_off = self.is_held || self.is_deaf || open_run(app.told()).is_some();
        let is_due = self.tab.session().mailbox().is_due();
        ensure(!is_due || is_put_off, || NEVER_WOKEN.into())?;
        self.check_stored()
    }

    /// Why each run of the session on screen started.
    pub(super) async fn causes(&self) -> Vec<RunCause> {
        let runs = self.phone.fold().await.root.runs.into_iter();
        runs.map(|run| run.cause).collect()
    }

    /// How many results of background work its transcript has.
    pub(super) async fn results_told(&self) -> usize {
        let transcript = self.phone.fold().await.root.transcript;
        let settles = |told: &&CommittedMessage| told.message.settles().is_some();
        transcript.iter().filter(settles).count()
    }

    /// Lets all behind the tab run for `time`, and the tab hear what comes of it.
    /// `false` if that was nothing.
    pub(super) async fn catch_up(&mut self, time: Duration) -> Result<bool, String> {
        sleep(time).await;
        let mut moved = false;
        while self.tap() || self.hear() {
            moved = true;
            self.note_sent();
            self.check()?;
        }
        self.pass();
        self.note_sent();
        self.check()?;
        Ok(moved)
    }

    /// Whether a session has `draft` as the tab left it.
    pub(super) fn is_tabs_draft(&self, draft: &str, of_tab: &str) -> bool {
        draft == of_tab || (self.phone_drafts && draft == PHONE_DRAFT)
    }

    pub(super) fn overhear(&mut self, session: usize, envelope: &Envelope) {
        self.overheard.note(session, envelope);
        if let AgentEvent::Steered { kind, text, .. } = &envelope.event
            && *kind == SteerKind::MessageDropped
        {
            self.censor.is_heeded(text);
        }
    }

    /// The world hears one event of an agent, which the tab knows nothing of. `false` once
    /// there is no more.
    pub(super) fn tap(&mut self) -> bool {
        let spoken = &mut self.tab.session_mut().spoken;
        let Ok((session, envelope)) = try_recv(&mut spoken.rx) else {
            return false;
        };
        let is_here = session == spoken.session;
        self.overhear(session, &envelope);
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
        if is_here {
            self.note_spoken(&envelope);
        }
        true
    }

    /// What plugins must hear for `envelope` of the session on screen.
    fn note_spoken(&mut self, envelope: &Envelope) {
        let origin = self.runs.observe(envelope);
        let task = envelope.subagent.as_ref();
        let task = task.map(|info| info.parent_tool_use_id.as_str());
        if let Some(event) = host_event_for(&envelope.event, task, origin) {
            let session = self.tab.app.state.session.id;
            let data = event.payload(Some(&session));
            self.spoken.push_back((event.name().to_owned(), data));
        }
    }

    /// The event loop takes what a plugin asked for once no tab holds it up.
    fn goad(&mut self) {
        if self.goad != Goad::Sent || self.tab.holds_plugins_up(Instant::now()) {
            return;
        }
        self.goad = Goad::Off;
        let app = &self.tab.app;
        let is_turn = |record: &&RunRecord| !matches!(record.cause, RunCause::Compact { .. });
        let turns = app.told().root.runs.iter().filter(is_turn);
        let is_late = turns.filter(|it| it.ended.is_some()).count() < self.turns;
        let is_at_work = open_run(app.told()).is_some()
            || !self.waiting.is_empty()
            || app.queue.in_flight().next().is_some();
        if is_late {
            self.fail(GOADED_LATE.into());
        }
        // After a gap the tab may have yet to hear that nothing runs any more.
        if !self.type_prompt() && !is_at_work && !self.resynced {
            self.fail(NOT_STARTED.into());
        }
    }

    /// `false` once the host has nothing more to tell the tab.
    pub(super) fn hear(&mut self) -> bool {
        let Ok(update) = try_recv(&mut self.tab.session_mut().host_rx) else {
            return false;
        };
        trace(format!("  told {}", outline(&update)));
        let before = chat_words(&mut self.tab.app);
        if let HostUpdate::Session(told) = &update
            && let Some(why) = queue_fault(self.tab.app.told(), &told.event)
        {
            self.fail(why.into());
        }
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
                SessionEvent::Background { wakes: true, .. } => self.left_wake = false,
                SessionEvent::ItemDropped { item, .. } => dropped = Some(item.clone()),
                SessionEvent::RunStarted {
                    cause: RunCause::Wake,
                    ..
                } => {
                    if !mem::take(&mut self.left_wake) && self.has_rested {
                        self.fail(IDLE_AHEAD_OF_A_WAKE.into());
                    }
                    if self.is_held {
                        self.fail(WOKEN_UNDER_A_HOLD.into());
                    }
                }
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
        self.note_rest();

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
        for record in view.root.runs.iter().filter(|it| it.ended.is_some()) {
            for item in record.cause.items() {
                self.waiting.remove(item);
            }
        }
        if let Some(item) = dropped {
            self.waiting.remove(&item);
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

    /// At a form it reads as waiting for the user, also with a result due.
    fn note_rest(&mut self) {
        let app = &self.tab.app;
        let is_at_work = open_run(app.told()).is_some() || !app.told().background.is_empty();
        let is_idle = SessionStatus::of(app) == SessionStatus::Idle;
        self.has_rested = !is_at_work && (self.has_rested || is_idle);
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
        self.goad();
        let status = SessionStatus::of(&self.tab.app);
        let view = self.tab.app.told();
        let open = open_run(view).filter(|open| !self.left_runs.contains(&open.run));
        if status == SessionStatus::Idle && (view.wakes || open.is_some()) {
            self.fail(IDLE_AT_WORK.into());
        }
        let _ = self.tab.notifications.reconcile(&status);
        self.tab.app.refresh();
        self.tab.app.sync_host();
    }

    /// The items the tab sent since the last look, by prompt.
    pub(super) fn note_sent(&mut self) {
        let censored = self.censor.dropped();
        for prompt in &mut self.prompts {
            if prompt.fate.is_none() && censored.contains(&prompt.text) {
                prompt.fate = Some(Fate::Censored);
            }
        }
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
                // One that goes out again does so behind what was typed since.
                self.is_reordered |= !prompt.items.is_empty();
                prompt.items.push(item.clone());
                prompt.awaits_cut = false;
                if prompt.fate == Some(Fate::Censored) {
                    // The run was cut that had it, so the tab takes it for lost.
                    prompt.fate = None;
                    self.censor.forgets(&prompt.text);
                }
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
    pub(super) fn sent(text: String, by_tab: bool) -> Self {
        Self {
            text,
            by_tab,
            items: Vec::new(),
            fate: None,
            was_dropped: false,
            told: false,
            awaits_cut: false,
        }
    }

    /// What the user did counts over what another client did.
    pub(super) fn doom(&mut self, fate: Fate) {
        self.was_dropped |= fate == Fate::Dropped;
        if fate != Fate::Dropped || self.fate.is_none() {
            self.fate = Some(fate);
        }
    }

    /// The user sent it, nobody took it back and it was told of no other end.
    pub(super) fn is_sent(&self) -> bool {
        self.by_tab && self.fate.is_none() && !self.told
    }

    /// Whoever sent it had it dropped, or cut the session.
    pub(super) fn is_known(&self) -> bool {
        match self.fate {
            Some(Fate::Removed | Fate::Cut | Fate::Rewound | Fate::Censored) => true,
            Some(Fate::Dropped) => !self.by_tab,
            None => false,
        }
    }
}

pub(super) fn is_prompt(message: &Message) -> bool {
    message.role == Role::User && !message.is_from_host() && message.user_text().is_some()
}

/// What the rewind picker hands the tab for its `nth` prompt.
pub(super) fn rewind_entry(told: &SessionView, nth: u8) -> Option<RewindEntry> {
    let messages = told.root.transcript.iter().map(|told| &*told.message);
    let prompts = messages
        .clone()
        .filter(|message| is_prompt(message))
        .count();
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
