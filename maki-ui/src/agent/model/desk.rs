//! A tab as the user has it before him, another client of its session, and what the two did.
//! It is the same on every host, and only a link can come between it and one far away.

use std::collections::{HashMap, HashSet};
use std::future::ready;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::KeyCode;
use futures::{FutureExt, StreamExt};
use maki_agent::SessionMailbox;
use maki_agent::channel::try_recv;
use maki_protocol::{
    CancelTarget, ClientInfo, ClientKind, Command, CommandKey, CommittedMessage, Cursor,
    CursorSide, DoneReason, MessageId, OpenSession, PromptInput, QueueItemId, ResumePoint,
    RunCause, RunId, RunOutcome, RunRecord, Seq, Sequenced, SessionApi, SessionEvent, SessionId,
    SessionView, SubscribeRequest, Subscriber, Subscription, SubscriptionId,
};
use maki_providers::{AgentError, ContentBlock, Message, Role};
use maki_server::LocalHost;
use maki_server::testing::sessions::{
    Censor, Checked, WORK, end_work, ensure, next_name, pick, queue_fault, trace,
};
use maki_storage::id::MakiId;
use tokio::task::{JoinHandle, unconstrained, yield_now};
use tokio::time::sleep;

use super::Step::{
    self, Call, Cancel, Censors, Draft, DraftAside, EndWork, Erase, Fail, Finish, Form, Overload,
    PhoneCancelAll, PhoneCancelItem, PhoneCancelRun, PhoneCompact, PhoneDraft, PhonePrompt,
    PhoneRemove, PhoneRewind, Remove, Rewind, Run, RunAll, Say, Type, TypeCompact,
};
use super::outline;
use super::script::Script;
use crate::agent::notes::{DROPPED, DROPPED_ON};
use crate::agent::shared_queue::{Asked, mint_key};
use crate::agent::{HostUpdate, Left, RemoteTab, TabQueue, tui_subscriber};
use crate::app::tests::open_pack_review;
use crate::app::{App, Msg, QueuedMessage, SubmitOutcome};
use crate::components::rewind_picker::{RewindEntry, RewindPicker, RewindPickerAction};
use crate::components::{Action, DisplayRole, Status, key};
use crate::event_loop::{RunNotificationState, SessionStatus, follow_host};

/// How the text of each prompt of the user starts, and of each of another client.
pub(super) const OWN_PROMPT: char = 'p';
const PHONE_PROMPT: char = 'q';
/// The same of each word for a subagent.
const ASIDE: char = 'x';
/// How a word of a reply starts, and the name of a call of the model.
pub(super) const REPLY: char = 'r';
pub(super) const CALL: char = 'c';
const PHONE: &str = "phone";
const COMPACT_COMMAND: &str = "/compact";
pub(super) const DRAFT_KEY: char = 'd';
pub(super) const PHONE_DRAFT: &str = "typed on the phone";
const REFUSED: &str = "the model refused";
const OVERLOADED: u16 = 529;
/// How the client says that the host may have acted on a command all the same.
pub(super) const MAY_HAVE_RUN: &str = "may have run";

/// Longer than a frame, a retry's backoff and any wait of a session's end.
/// The clock is paused, so it passes once nothing else is left to do.
pub(super) const A_WHILE: Duration = Duration::from_secs(60);
pub(super) const A_TICK: Duration = Duration::from_millis(1);
/// How often the world may come to rest and find more to do.
pub(super) const MAX_ROUNDS: usize = 200;

const PHONE_CUT_OFF: &str = "the host takes no second client";
const NOT_A_STEP: &str = "is no step of a session on this host";
const LEFT_ALREADY: &str = "the user is on the session";
const HOST_TASK_ENDED: &str = "the tab let go of its session";
const DRAINED_WITH_PROMPTS: &str = "the tab heard the queue drained with prompts in it";
const TAKEN_FOR_ITS_OWN: &str = "the tab takes another client's prompt for its own";
pub(super) const IDLE_AHEAD_OF_A_WAKE: &str = "the tab read as idle ahead of the run of a result";
const IDLE_AT_WORK: &str = "a pass reads as idle, and the host has a run or a result that waits";
pub(super) const WOKEN_UNDER_A_HOLD: &str = "a held wake ran";
pub(super) const NEVER_WOKEN: &str = "the result starts no run";
const REFUSED_FOR_THE_LINK: &str = "a prompt that could wait for the link was refused";
const IDLE_IN_A_RUN: &str = "the user knows of an open run, and the tab reads";
const HOST_STILL_QUEUES: &str = "the host still has prompts queued";
pub(super) const HOST_STILL_RUNS: &str = "the host still has a run open";
const OTHER_FOLD: &str = "the tab folded another session than a client that just came";
const NEVER_IDLE: &str = "the tab works for good";
pub(super) const PANEL_NOT_EMPTY: &str = "the panel still lists prompts";
const NEVER_NOTIFIED: &str = "the end of a turn is never notified";
pub(super) const STILL_TRACKED: &str = "the tab still tracks";
const STILL_IN_FLIGHT: &str = "still in flight";
const OUT_OF_ORDER: &str = "the rows are out of order";

/// Another client of the tab's session. It sends without waiting for the
/// host's answer, so its commands interleave with the tab's.
pub(super) struct Phone {
    pub(super) host: Arc<LocalHost>,
    session: SessionId,
    subscription: Subscription,
    pub(super) view: SessionView,
    /// A cancel of all or a rewind the host has yet to answer. It hits what is
    /// there once it lands.
    pub(super) stopping: Vec<(Fate, JoinHandle<()>)>,
    /// The same for a cancel of one run or item.
    cancelling: Vec<JoinHandle<()>>,
}

pub(in crate::agent) fn phone_request(
    session: &SessionId,
    rebind: Option<SubscriptionId>,
) -> SubscribeRequest {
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
    pub(super) async fn attach(host: &Arc<LocalHost>, session: SessionId) -> Self {
        let subscription = host.subscribe(phone_request(&session, None)).await;
        Self {
            host: Arc::clone(host),
            session,
            subscription: subscription.expect(PHONE_CUT_OFF),
            view: SessionView::default(),
            stopping: Vec::new(),
            cancelling: Vec::new(),
        }
    }

    /// Reads what reached it by now. A stream the host dropped starts over
    /// from the fold.
    pub(super) async fn look(&mut self) -> &SessionView {
        let mut rounds = 0..MAX_ROUNDS;
        loop {
            // Or tokio says that nothing is there after the first hundred or so.
            match unconstrained(self.subscription.events.next()).now_or_never() {
                Some(Some(told)) => self.view.apply(&told),
                Some(None) if rounds.next().is_some() => {
                    let request = phone_request(&self.session, Some(self.subscription.id.clone()));
                    let Ok(again) = self.host.subscribe(request).await else {
                        break;
                    };
                    self.subscription = again;
                    self.view = SessionView::default();
                }
                _ => break,
            }
        }
        &self.view
    }

    /// Its user goes, which a host that counts its clients has to hear.
    pub(super) fn leave(&self) -> impl Future<Output = ()> + use<> {
        let (host, id) = (Arc::clone(&self.host), self.subscription.id.clone());
        async move {
            let _ = host.detach(&id).await;
        }
    }

    fn post(&self, command: Command) -> (CommandKey, JoinHandle<()>) {
        let key = mint_key();
        let (host, by) = (Arc::clone(&self.host), self.subscription.id.clone());
        let named = key.clone();
        let sent = tokio::spawn(async move {
            // A refusal is as good as an ack: it changes nothing.
            let _ = host.send(&by, named, command).await;
        });
        (key, sent)
    }

    /// Returns the item the command queues, if it does.
    pub(super) fn send(&self, command: Command) -> QueueItemId {
        QueueItemId(self.post(command).0.0)
    }

    fn stop(&mut self, command: Command, fate: Fate) {
        let (_, sent) = self.post(command);
        self.stopping.push((fate, sent));
    }

    fn cancel(&mut self, target: CancelTarget) {
        let (_, sent) = self.post(Command::Cancel { target });
        self.cancelling.push(sent);
    }

    /// Whether a run may yet be cut by what it sent.
    pub(super) fn is_cutting(&self) -> bool {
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
        let fresh = self.host.subscribe(request).await;
        let fresh = fresh.expect(PHONE_CUT_OFF);
        let is_news = |told: &Sequenced| ready(!matches!(told.event, SessionEvent::ReplayComplete));
        let told = fresh.events.take_while(is_news).collect().await;
        let _ = self.host.detach(&fresh.id).await;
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
    /// Every item it went out under. The next process can send it again.
    pub(super) items: Vec<QueueItemId>,
    pub(super) fate: Option<Fate>,
    /// Another client dropped it, whatever the user did since.
    pub(super) was_dropped: bool,
    /// The tab said what became of it.
    pub(super) told: bool,
    /// The host had it at some rest, so no end of it loses the prompt.
    pub(super) has_rested: bool,
}

impl Prompt {
    fn sent(text: String, by_tab: bool) -> Self {
        Self {
            text,
            by_tab,
            items: Vec::new(),
            fate: None,
            was_dropped: false,
            told: false,
            has_rested: false,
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

    /// The user will not have it run.
    pub(super) fn is_taken_back(&self) -> bool {
        self.by_tab && matches!(self.fate, Some(Fate::Removed | Fate::Cut))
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

/// What of the chat the test knows: the prompts, the words of the replies and
/// the calls, in order.
pub(super) type Words = Vec<String>;

/// Whether it is a prompt, a word of a reply or a call.
fn is_followed(word: &str) -> bool {
    word.starts_with([OWN_PROMPT, PHONE_PROMPT, REPLY, CALL])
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

fn is_cancelled(record: &RunRecord) -> bool {
    let outcome = record.ended.as_ref().map(|end| &end.outcome);
    matches!(
        outcome,
        Some(RunOutcome::Done {
            reason: DoneReason::Cancelled,
            ..
        })
    )
}

fn is_prompt(told: &&CommittedMessage) -> bool {
    let message = &told.message;
    message.role == Role::User && !message.is_from_host() && message.user_text().is_some()
}

/// What the rewind picker hands the tab for its `nth` prompt.
fn rewind_entry(told: &SessionView, nth: u8) -> Option<RewindEntry> {
    let transcript = told.root.transcript.iter();
    let at = pick(nth, transcript.clone().filter(is_prompt).count())?;
    let mut picker = RewindPicker::new();
    picker
        .open(transcript.map(|told| &*told.message), &[])
        .ok()?;
    for _ in 0..at {
        picker.handle_key(key(KeyCode::Down));
    }
    match picker.handle_key(key(KeyCode::Enter)) {
        RewindPickerAction::Select(entry) => Some(entry),
        _ => None,
    }
}

/// What an update of the host says to somebody who reads along.
#[derive(Default)]
struct News {
    /// What the root said.
    said: Words,
    /// An item that is over and never ran.
    gone: Vec<QueueItemId>,
    /// The chat may be drawn anew.
    redraws: bool,
    /// The host took it, and all it told of that is read.
    took: Option<QueueItemId>,
}

pub(super) struct Desk {
    pub(super) id: MakiId,
    /// In a box, or each move of it takes more of the stack than a test has to spare.
    pub(super) app: Box<App>,
    /// `None` once the user left the session.
    pub(super) tab: Option<RemoteTab>,
    pub(super) queue: TabQueue,
    pub(super) notifications: RunNotificationState,
    pub(super) phone: Phone,
    script: Script,
    pub(super) censor: Censor,
    /// Commands and events take their time over a link, and one that breaks takes some.
    is_far: bool,
    pub(super) prompts: Vec<Prompt>,
    /// What the tab sent whose end it has not heard.
    waiting: HashSet<QueueItemId>,
    /// What the user took out of the queue, to send it again or for good.
    removed: HashSet<QueueItemId>,
    /// The compactions the phone asked for.
    phone_items: Vec<QueueItemId>,
    /// Items and runs some client meant to stop.
    stopped_items: HashSet<QueueItemId>,
    pub(super) stopped_runs: HashSet<RunId>,
    /// Somebody stopped whatever the host had by then.
    stopped_all: bool,
    /// Those of them the tab no longer follows, since Esc or its rewind.
    pub(super) left_items: HashSet<QueueItemId>,
    pub(super) left_runs: HashSet<RunId>,
    /// The run that said each word, as the tab heard it.
    said_in: HashMap<String, RunId>,
    /// What was in the transcript as its agent has it, where a test hears that.
    pub(super) said: HashSet<String>,
    /// Every item the tab sent.
    known: HashSet<QueueItemId>,
    /// The tab took a fold, which tells no single end.
    pub(super) resynced: bool,
    pub(super) compacted: bool,
    /// What the summaries say, which are no replies.
    pub(super) summaries: HashSet<String>,
    pub(super) rewound: bool,
    /// How many rewinds somebody asked for.
    pub(super) rewinds: usize,
    pub(super) phone_drafts: bool,
    /// Somebody changed the order of the queue.
    pub(super) is_reordered: bool,
    /// The tab read as idle since it last knew of a run or a task.
    has_rested: bool,
    /// The user stopped the run a result was about to start, and no other result waits
    /// since. The host may have started it by then, or never hear of that.
    left_wake: bool,
    /// An agent of a process before goes on, and no host knows what it still has to say.
    pub(super) has_ghosts: bool,
    /// Its host heard that the user is at a form.
    pub(super) is_held: bool,
    /// The other session the user asked the host for.
    pub(super) asked: Option<Box<OpenSession>>,
    failed: Option<String>,
}

impl Desk {
    pub(super) fn new(
        (app, tab): (Box<App>, RemoteTab),
        phone: Phone,
        (script, censor): (&Script, &Censor),
        is_far: bool,
    ) -> Self {
        Self {
            id: tab.session(),
            app,
            queue: tab.queue.clone(),
            tab: Some(tab),
            notifications: RunNotificationState::default(),
            phone,
            script: script.clone(),
            censor: censor.clone(),
            is_far,
            prompts: Vec::new(),
            waiting: HashSet::new(),
            removed: HashSet::new(),
            phone_items: Vec::new(),
            stopped_items: HashSet::new(),
            stopped_runs: HashSet::new(),
            stopped_all: false,
            left_items: HashSet::new(),
            left_runs: HashSet::new(),
            said_in: HashMap::new(),
            said: HashSet::new(),
            known: HashSet::new(),
            resynced: false,
            compacted: false,
            summaries: HashSet::new(),
            rewound: false,
            rewinds: 0,
            phone_drafts: false,
            is_reordered: false,
            has_rested: false,
            left_wake: false,
            has_ghosts: false,
            is_held: false,
            asked: None,
            failed: None,
        }
    }

    pub(super) fn take_tab(&mut self) -> RemoteTab {
        self.tab.take().expect(LEFT_ALREADY)
    }

    /// The user goes, and the tab hears out its host.
    pub(super) fn leave(&mut self) -> impl Future<Output = Left> + use<> {
        let told = self.app.told().clone();
        self.take_tab().leave(told)
    }

    /// The user goes on in another tab on the session, whose host ended under the last one.
    pub(super) fn go_on_in(&mut self, app: App, tab: RemoteTab) {
        *self.app = app;
        self.queue = tab.queue.clone();
        self.tab = Some(tab);
        self.notifications = RunNotificationState::default();
        self.waiting.clear();
        self.resynced = true;
        self.has_rested = false;
        self.left_wake = false;
    }

    pub(super) fn is_finished(&self) -> bool {
        self.tab.as_ref().is_none_or(RemoteTab::is_finished)
    }

    fn next_prompt(&mut self, by_tab: bool) -> String {
        let who = if by_tab { OWN_PROMPT } else { PHONE_PROMPT };
        let text = format!("{who}{}", next_name());
        self.prompts.push(Prompt::sent(text.clone(), by_tab));
        text
    }

    /// Whether that started a run.
    pub(super) fn type_prompt(&mut self) -> bool {
        let text = self.next_prompt(true);
        let typed = QueuedMessage {
            text,
            images: Vec::new(),
        };
        let SubmitOutcome::Started(actions) = self.app.submit_prompt(typed) else {
            return false;
        };
        self.dispatch(actions);
        true
    }

    pub(super) fn type_command(&mut self, command: &str) {
        self.app.input_box.set_input("");
        for typed in command.chars() {
            self.press(KeyCode::Char(typed));
        }
        self.press(KeyCode::Enter);
    }

    fn type_aside(&mut self) {
        let mut subagents = 1..self.app.chats.len();
        let at = subagents.find(|at| self.app.chats[*at].takes_messages());
        let Some(at) = at.filter(|_| !self.app.any_overlay_open()) else {
            return;
        };
        self.app.set_active_chat(at);
        for typed in format!("{ASIDE}{} ", next_name()).chars() {
            self.press(KeyCode::Char(typed));
        }
        self.app.set_active_chat(0);
    }

    /// What the user typed for subagents and did not send.
    pub(super) fn aside(&self) -> Words {
        let chats = self.app.chats.iter().skip(1);
        chats.flat_map(|chat| words_of(&chat.draft.text)).collect()
    }

    pub(super) fn press(&mut self, code: KeyCode) {
        let actions = self.app.update(Msg::Key(key(code)));
        self.dispatch(actions);
    }

    /// What the event loop does about them.
    fn dispatch(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::SendMessage(message) => {
                    self.notifications = RunNotificationState::default();
                    self.app.send_started(message);
                }
                Action::CancelAgent => {
                    self.note_cancel();
                    self.notifications = RunNotificationState::default();
                }
                Action::CancelSubagent { tool_use_id } => {
                    self.queue.cancel_subagent(tool_use_id, self.app.told());
                }
                Action::StopTask(call) if self.is_far => self.queue.stop_task(call),
                // No plugin host is there to stop the work of a moved call.
                Action::StopTask(call) => {
                    if let Ok(mailbox) = SessionMailbox::open(self.id) {
                        mailbox.cancel_call(&call.0);
                    }
                }
                Action::ShellCommand {
                    id,
                    line,
                    command,
                    visible,
                } => self.queue.run_shell(id, line, command, visible),
                Action::Rewind(cursor) => self.app.send_rewind(cursor),
                Action::Compact(extra) => {
                    self.notifications = RunNotificationState::default();
                    self.app.queue_compact(extra);
                }
                Action::OpenElsewhere { request, .. } => self.asked = Some(request),
                _ => {}
            }
        }
    }

    /// Esc stops the run on screen and all the user sent. The panel lets go of a
    /// prompt before its bubble shows, so that is not only what is in sight.
    fn note_cancel(&mut self) {
        let view = self.app.told();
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
            if prompt.items.iter().any(|item| left.contains(item)) {
                prompt.doom(Fate::Cut);
            }
        }
    }

    /// What the tab knows to run, or is about to, may stop.
    fn note_stopped(&mut self) {
        self.stopped_items.extend(self.known.iter().cloned());
        self.stopped_items.extend(self.phone_items.iter().cloned());
        let open = open_run(self.app.told()).map(|open| open.run.clone());
        self.stopped_runs.extend(open);
    }

    /// All sent so far may stop: a client cancelled all, or cut the session.
    fn note_stop(&mut self, fate: Fate) {
        self.stopped_all = true;
        for prompt in &mut self.prompts {
            self.stopped_items.extend(prompt.items.iter().cloned());
            prompt.doom(fate);
        }
        self.note_stopped();
    }

    fn doom(&mut self, item: &QueueItemId, fate: Fate) {
        let mut prompts = self.prompts.iter_mut();
        if let Some(prompt) = prompts.find(|prompt| prompt.items.contains(item)) {
            prompt.doom(fate);
        }
    }

    /// What the user, the other client, the model or the work of a call does on any host.
    pub(super) async fn take(&mut self, step: Step) -> Checked {
        match step {
            Type => {
                self.type_prompt();
            }
            TypeCompact => self.type_command(COMPACT_COMMAND),
            Remove(nth) => {
                let own = self.queue.own_panel(self.app.told());
                if let Some(at) = pick(nth, own.len()) {
                    let item = &own[at];
                    self.app.queue.tab.remove(item);
                    self.waiting.remove(item);
                    self.doom(item, Fate::Removed);
                    self.removed.insert(item.clone());
                }
            }
            Cancel => {
                let was_due = self.app.told().wakes;
                self.press(KeyCode::Esc);
                self.press(KeyCode::Esc);
                if was_due && !self.app.told().wakes {
                    // Nobody can name that run, so all goes that the host has by then.
                    self.left_wake = true;
                    self.note_stop(Fate::Dropped);
                }
                if self.app.any_overlay_open() {
                    self.press(KeyCode::Esc);
                }
            }
            Rewind(nth) => self.rewind(nth),
            Draft => self.press(KeyCode::Char(DRAFT_KEY)),
            Erase => {
                let draft = self.app.draft().text;
                if draft.ends_with(DRAFT_KEY) && self.app.told().draft == draft {
                    self.press(KeyCode::Backspace);
                }
            }
            DraftAside => self.type_aside(),
            Form if self.app.any_overlay_open() => self.app.close_all_overlays(),
            Form => open_pack_review(&mut self.app),
            PhonePrompt => {
                let input = PromptInput {
                    text: self.next_prompt(false),
                    images: Vec::new(),
                };
                let item = self.phone.send(Command::Prompt { input });
                if let Some(sent) = self.prompts.last_mut() {
                    sent.items.push(item);
                }
            }
            PhoneCompact => {
                let compact = Command::Compact { instructions: None };
                self.phone_items.push(self.phone.send(compact));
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
                if let Some(item) = self.phone_item(nth, true).await {
                    self.stopped_items.insert(item.clone());
                    self.doom(&item, Fate::Dropped);
                    self.phone.cancel(CancelTarget::Item { item });
                }
            }
            PhoneCancelAll => {
                // It also stops the run of a wake, which no item of a prompt
                // names.
                let open = open_run(self.phone.look().await).map(|open| open.run.clone());
                self.stopped_runs.extend(open);
                let target = CancelTarget::All;
                self.phone.stop(Command::Cancel { target }, Fate::Dropped);
            }
            PhoneRemove(nth) => {
                if let Some(item) = self.phone_item(nth, false).await {
                    self.doom(&item, Fate::Dropped);
                    self.phone.send(Command::QueueRemove { item });
                }
            }
            PhoneRewind(nth) => {
                let transcript = &self.phone.look().await.root.transcript;
                let prompts = transcript.iter().filter(is_prompt);
                let prompts: Vec<MessageId> = prompts.map(|told| told.id.clone()).collect();
                if let Some(at) = pick(nth, prompts.len()) {
                    self.rewound = true;
                    self.rewinds += 1;
                    let to = Cursor {
                        message: prompts[at].clone(),
                        side: CursorSide::Before,
                    };
                    self.phone.stop(Command::Rewind { to }, Fate::Rewound);
                }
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
            Censors => self.censor.arm(),
            Run(turns) => {
                for _ in 0..turns {
                    yield_now().await;
                }
            }
            RunAll => sleep(A_TICK).await,
            _ => return Err(format!("{step:?} {NOT_A_STEP}")),
        }
        Ok(())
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

    fn rewind(&mut self, nth: u8) {
        let Some(entry) = rewind_entry(self.app.told(), nth) else {
            return;
        };
        let actions = self.app.rewind_to(entry);
        if actions.is_empty() {
            return;
        }
        self.rewound = true;
        self.rewinds += 1;
        self.note_stopped();
        self.dispatch(actions);
        // What is on screen goes, and nothing waits.
        let shown = chat_words(&mut self.app);
        for prompt in &mut self.prompts {
            self.stopped_items.extend(prompt.items.iter().cloned());
            // One a summary stands for goes with that, or stays with it.
            let is_there = shown.contains(&prompt.text) || self.said.contains(&prompt.text);
            if !prompt.by_tab || is_there {
                self.removed.extend(prompt.items.iter().cloned());
                prompt.doom(Fate::Rewound);
            }
        }
    }

    /// `false` once the host has nothing more to tell the tab.
    pub(super) fn hear(&mut self) -> bool {
        let update = self.tab.as_mut().map(|tab| try_recv(&mut tab.host_rx));
        let Some(Ok(update)) = update else {
            return false;
        };
        trace(format!("  told {}", outline(&update)));
        let before = chat_words(&mut self.app);
        let last_notes = match &update {
            HostUpdate::Over(_) => self.queue.notes(&update, self.app.told()),
            _ => Vec::new(),
        };
        let flashed = self.app.flash_text().map(str::to_owned);
        let News {
            said,
            mut gone,
            redraws,
            took,
        } = self.read(&update);
        let actions = follow_host(&mut self.app, &mut self.notifications, update);
        self.dispatch(actions);
        self.note_rest();
        if self.app.has_drained() {
            self.note_drained();
        }
        if let Some(item) = took {
            let view = self.app.told();
            let runs = open_run(view).is_some_and(|open| open.cause.items().contains(&item));
            let waits = view.queue.iter().any(|queued| queued.id == item);
            gone.extend((!runs && !waits).then_some(item));
        }
        let runs = self.app.told().root.runs.iter();
        for record in runs.filter(|it| it.ended.is_some()) {
            for item in record.cause.items() {
                self.waiting.remove(item);
            }
        }
        for item in gone {
            self.waiting.remove(&item);
            let flash = self.app.flash_text().map(str::to_owned);
            let mut prompts = self.prompts.iter_mut();
            if let Some(prompt) = prompts.find(|prompt| prompt.items.contains(&item)) {
                let is_news = flash != flashed;
                let mut heard = flash.iter().filter(|_| is_news).chain(&last_notes);
                prompt.told |= heard.any(|it| it.contains(&prompt.text));
            }
        }
        self.note_words(&before, said, redraws);
        true
    }

    /// Ahead of the tab.
    fn read(&mut self, update: &HostUpdate) -> News {
        let mut news = News::default();
        match update {
            HostUpdate::Session(told) => {
                if self.app.is_own_cut(told) {
                    // The cut took what was on screen.
                    self.waiting.retain(|item| !self.removed.contains(item));
                }
                if let Some(why) = queue_fault(self.app.told(), told) {
                    self.fail(why.into());
                }
                if told.origin.is_none() {
                    self.read_event(&told.event, &mut news);
                }
            }
            HostUpdate::Resync(view) => {
                news.redraws = true;
                self.resynced = true;
                let open = open_run(view).map(|open| open.cause.items());
                self.waiting.retain(|item| {
                    view.queue.iter().any(|queued| queued.id == *item)
                        || open.is_some_and(|items| items.contains(item))
                });
            }
            HostUpdate::Answered(Asked::Item(item), Ok(_)) => news.took = Some(item.clone()),
            HostUpdate::Answered(Asked::Item(item), Err(_)) => {
                // Of a prompt that may have got there the host says so later.
                let notes = self.queue.notes(update, self.app.told());
                let note = notes.first().map(String::as_str);
                match note.is_some() || !self.is_far {
                    true => news.gone.push(item.clone()),
                    false => news.took = Some(item.clone()),
                }
                if self.is_far {
                    self.read_refusal(item, note);
                }
            }
            HostUpdate::Answered(Asked::Rewind(_), _) => news.redraws = true,
            HostUpdate::Over(end) => {
                let gone = self.queue.gone_with(*end, self.app.told()).into_iter();
                news.gone.extend(gone.map(|(item, _)| item));
            }
            _ => {}
        }
        news
    }

    fn read_event(&mut self, event: &SessionEvent, news: &mut News) {
        match event {
            SessionEvent::MessageChunk { delta, .. } => news.said.extend(words_of(delta)),
            SessionEvent::MessageCommitted(told) => news.said = message_words(&told.message),
            SessionEvent::ToolCall { call } => news.said.push(call.id.0.clone()),
            SessionEvent::ItemDropped { item, .. } => news.gone.push(item.clone()),
            // The agent said so before, where a test hears that.
            SessionEvent::Compaction { .. } => self.compacted |= self.is_far,
            SessionEvent::HistoryReset { messages, .. } => news.redraws = messages.is_empty(),
            SessionEvent::Background { wakes: true, .. } => self.left_wake = false,
            SessionEvent::RunStarted {
                cause: RunCause::Wake,
                ..
            } => {
                if !mem::take(&mut self.left_wake) && self.has_rested && !self.has_ghosts {
                    self.fail(IDLE_AHEAD_OF_A_WAKE.into());
                }
                if self.is_held {
                    self.fail(WOKEN_UNDER_A_HOLD.into());
                }
            }
            _ => {}
        }
    }

    /// A prompt waits for a link that is gone.
    fn read_refusal(&mut self, item: &QueueItemId, note: Option<&str>) {
        let mut prompts = self.prompts.iter();
        let is_wanted = prompts.any(|prompt| prompt.items.contains(item) && prompt.fate.is_none());
        let refused = note.filter(|note| note.starts_with(DROPPED));
        if is_wanted && refused.is_some_and(|it| !it.contains(DROPPED_ON)) {
            self.fail(REFUSED_FOR_THE_LINK.into());
        }
    }

    /// Whether the user cancelled or removed it, so its end is no news.
    fn is_let_go(&self, item: &QueueItemId) -> bool {
        self.left_items.contains(item) || self.removed.contains(item)
    }

    /// Over a link one more prompt can be on its way by then, or the host be another one.
    fn note_drained(&mut self) {
        let view = self.app.told();
        let mut queue = view.queue.iter();
        let why = match open_run(view) {
            Some(open) => Some(format!(
                "the tab heard the queue drained in run {:?}",
                open.run
            )),
            None if self.is_far => None,
            None if queue.any(|it| !self.is_let_go(&it.id)) => Some(DRAINED_WITH_PROMPTS.into()),
            None => None,
        };
        if let Some(why) = why {
            self.fail(why);
        }
    }

    /// At a form it reads as waiting for the user, also with a result due.
    fn note_rest(&mut self) {
        let view = self.app.told();
        let is_at_work = open_run(view).is_some() || !view.background.is_empty();
        let is_idle = SessionStatus::of(&self.app) == SessionStatus::Idle;
        self.has_rested = !is_at_work && (self.has_rested || is_idle);
    }

    /// What is new on screen is of no run the user cut.
    fn note_words(&mut self, before: &Words, said: Words, redraws: bool) {
        let Some(open) = self.app.told().root.runs.last().cloned() else {
            return;
        };
        let items = open.cause.items();
        let is_own = items.iter().any(|item| self.known.contains(item));
        // A host far away starts a run before it hears of the Esc, maybe with a steer of the
        // phone. The run of another client's prompt still shows, cut.
        let is_left = |item: &QueueItemId| {
            self.left_items.contains(item) || self.is_far && !self.known.contains(item)
        };
        if is_own && items.iter().all(is_left) {
            self.left_runs.insert(open.run.clone());
        }
        for word in said {
            let run = self.said_in.entry(word);
            run.or_insert_with(|| open.run.clone());
        }
        if redraws || !self.left_runs.contains(&open.run) {
            return;
        }
        let now = chat_words(&mut self.app);
        let mut new = now.iter().filter(|word| !before.contains(word));
        if let Some(word) = new.find(|word| word.starts_with([REPLY, CALL])) {
            self.fail(format!("{word} shows, though the user cut its run"));
        }
    }

    pub(super) fn fail(&mut self, why: String) {
        self.failed.get_or_insert(why);
    }

    pub(super) fn act_on_what_is_due(&mut self) {
        let due = mem::take(&mut self.app.pending_actions);
        self.dispatch(due);
    }

    /// What the event loop does after it drained its channels.
    pub(super) fn pass(&mut self) {
        self.act_on_what_is_due();
        let status = SessionStatus::of(&self.app);
        let view = self.app.told();
        let open = open_run(view).filter(|open| !self.left_runs.contains(&open.run));
        let is_at_work = !self.is_far && (view.wakes || open.is_some());
        if status == SessionStatus::Idle && is_at_work {
            self.fail(IDLE_AT_WORK.into());
        }
        let _ = self.notifications.reconcile(&status);
        self.app.sync_host();
    }

    /// The items the tab sent since the last look, by prompt, and the stops of the phone
    /// that may have landed.
    pub(super) fn note_sent(&mut self) {
        // Far away nobody hears whether an agent heeded the plugin.
        let censored = match self.is_far {
            true => self.censor.denied(),
            false => self.censor.dropped(),
        };
        for prompt in &mut self.prompts {
            if prompt.fate.is_none() && censored.contains(&prompt.text) {
                prompt.fate = Some(Fate::Censored);
            }
        }
        for (item, text, is_own) in self.app.queue.unsettled() {
            if !is_own || !self.known.insert(item.clone()) {
                continue;
            }
            let mut others = self.prompts.iter().filter(|prompt| !prompt.by_tab);
            if others.any(|prompt| prompt.items.contains(&item)) {
                self.failed.get_or_insert(TAKEN_FOR_ITS_OWN.into());
            }
            self.waiting.insert(item.clone());
            let mut prompts = self.prompts.iter_mut();
            if let Some(prompt) = prompts.find(|it| it.by_tab && Some(&it.text) == text.as_ref()) {
                // One that goes out again does so behind what was typed since.
                self.is_reordered |= !prompt.items.is_empty();
                prompt.items.push(item);
                if prompt.fate == Some(Fate::Censored) && !self.is_far {
                    // The run was cut that had it, so the tab takes it for lost.
                    prompt.fate = None;
                    self.censor.forgets(&prompt.text);
                }
            }
        }
        for (fate, sent) in mem::take(&mut self.phone.stopping) {
            self.note_stop(fate);
            if self.is_far {
                // One the host woke meanwhile, which the tab may have yet to hear of.
                let found = self.phone.view.root.runs.last();
                self.stopped_runs.extend(found.map(|it| it.run.clone()));
            }
            if !sent.is_finished() {
                self.phone.stopping.push((fate, sent));
            }
        }
    }

    /// What must hold at any time.
    pub(super) fn check(&mut self) -> Checked {
        if let Some(why) = self.failed.take() {
            return Err(why);
        }
        if self.tab.is_none() {
            return Ok(());
        }
        ensure(!self.is_finished(), || HOST_TASK_ENDED.into())?;
        let app = &self.app;
        let open = open_run(app.told()).filter(|open| !self.left_runs.contains(&open.run));
        ensure(open.is_none() || app.status == Status::Streaming, || {
            format!("{IDLE_IN_A_RUN} {:?}", app.status)
        })?;
        ensure(self.waiting.is_empty() || app.is_working(), || {
            let waiting = self.named(&self.waiting);
            format!("the tab reads idle, though {waiting} it sent is not over")
        })?;
        let words = chat_words(&mut self.app);
        for (at, word) in words.iter().enumerate() {
            ensure(!words[..at].contains(word), || {
                format!("{word} shows twice: {words:?}")
            })?;
        }
        Ok(())
    }

    /// Whether the host has `draft` as the tab left it.
    pub(super) fn is_known_draft(&self, draft: &str) -> bool {
        draft == self.app.draft().text || self.phone_drafts && draft == PHONE_DRAFT
    }

    /// Whether nothing the tab sent is on its way.
    pub(super) fn is_at_rest(&self) -> bool {
        self.waiting.is_empty() && self.app.queue.unsettled().is_empty()
    }

    /// The prompts behind `items`.
    fn named<'a>(&self, items: impl IntoIterator<Item = &'a QueueItemId>) -> String {
        let names: Vec<&str> = items
            .into_iter()
            .map(|item| {
                let mut prompts = self.prompts.iter();
                let prompt = prompts.find(|prompt| prompt.items.contains(item));
                prompt.map_or("a compaction", |prompt| &prompt.text)
            })
            .collect();
        names.join(", ")
    }

    /// Whatever the tab missed, no prompt it sent is left once nothing moves.
    pub(super) fn check_let_go(&self) -> Checked {
        let left = self.queue.tracked();
        ensure(left.is_empty(), || format!("{STILL_TRACKED} {left:?}"))?;
        let unsettled = self.app.queue.unsettled();
        ensure(unsettled.is_empty(), || {
            let items = unsettled.iter().map(|(item, ..)| item);
            format!("{STILL_IN_FLIGHT}: {}", self.named(items))
        })
    }

    /// What must hold on any host once nothing is left to do, with `view` as a client that
    /// just came was told the session. `ran_before` ran on a host that is gone.
    pub(super) fn check_settled(
        &mut self,
        view: &SessionView,
        ran_before: &HashSet<QueueItemId>,
    ) -> Checked {
        ensure(view.queue.is_empty(), || HOST_STILL_QUEUES.into())?;
        ensure(open_run(view).is_none(), || HOST_STILL_RUNS.into())?;
        let app = &self.app;
        // The one that just came may be dropped before it hears who is there.
        let without_clients = |view: &SessionView| SessionView {
            clients: Vec::new(),
            ..view.clone()
        };
        let is_same = without_clients(app.told()) == without_clients(view);
        ensure(is_same, || {
            format!("{OTHER_FOLD}: {:?}, not {view:?}", app.told())
        })?;
        let is_idle = matches!(app.status, Status::Idle | Status::Error { .. });
        ensure(is_idle && !app.is_working(), || {
            format!("{NEVER_IDLE} as {:?}", app.status)
        })?;
        ensure(app.queue.tab.panel_len(app.told()) == 0, || {
            PANEL_NOT_EMPTY.into()
        })?;
        ensure(!self.notifications.waiting_for_drain(), || {
            NEVER_NOTIFIED.into()
        })?;
        self.check_let_go()?;
        self.check_runs(view)?;
        self.check_words(view)?;
        self.check_prompts(view, ran_before)
    }

    /// A cancel hits only what the user saw, or another client named.
    fn check_runs(&self, view: &SessionView) -> Checked {
        for record in view.root.runs.iter().filter(|it| is_cancelled(it)) {
            let items = record.cause.items();
            let typed_after =
                |item: &&QueueItemId| self.known.contains(item) && !self.left_items.contains(item);
            if self.left_runs.contains(&record.run)
                && let Some(item) = items.iter().find(typed_after)
            {
                let name = self.named([item]);
                return Err(format!("{name} went with a run the user cut before"));
            }
            // A stop of what else was there hits the run of a result that nobody saw yet, and
            // one from far away what it finds there.
            let has_stopped = self.rewound || self.stopped_all || !self.stopped_items.is_empty();
            let is_woken = record.cause == RunCause::Wake && has_stopped;
            let is_own = items.iter().any(|item| self.known.contains(item));
            let is_meant = is_woken
                || self.is_far && self.rewound && !is_own
                || self.stopped_runs.contains(&record.run)
                || items.iter().any(|item| self.stopped_items.contains(item));
            ensure(is_meant, || {
                let named = self.named(items);
                format!("the run of {named} was cut, though nobody meant it")
            })?;
        }
        Ok(())
    }

    /// Whether the user cut the run `word` is of.
    pub(super) fn is_left(&self, word: &str) -> bool {
        let run = self.said_in.get(word);
        let mut prompts = self.prompts.iter().filter(|prompt| prompt.text == word);
        run.is_some_and(|run| self.left_runs.contains(run))
            || prompts.any(|it| it.items.iter().any(|item| self.left_items.contains(item)))
    }

    /// The rows agree with the transcript.
    fn check_words(&mut self, view: &SessionView) -> Checked {
        let is_reply = |word: &String| !self.summaries.contains(word);
        let mut told = transcript_words(view);
        told.retain(is_reply);
        let mut shown = chat_words(&mut self.app);
        shown.retain(is_reply);
        let seen = format!("shown {shown:?}, told {told:?}");
        let is_summed_up = self.is_far && self.compacted;
        for word in &told {
            ensure(
                shown.contains(word) || self.is_left(word) || is_summed_up,
                || format!("{word} does not show: {seen}"),
            )?;
        }
        let common = |words: &Words, others: &Words| -> Words {
            // One cut before it ran stays where it was typed.
            let is_placed = |word: &&String| others.contains(word) && !self.is_left(word);
            words.iter().filter(is_placed).cloned().collect()
        };
        ensure(common(&told, &shown) == common(&shown, &told), || {
            format!("{OUT_OF_ORDER}: {seen}")
        })
    }

    /// No prompt is lost, and each that ran has its bubble.
    fn check_prompts(&mut self, view: &SessionView, ran_before: &HashSet<QueueItemId>) -> Checked {
        let told = transcript_words(view);
        let shown = chat_words(&mut self.app);
        let draft = self.app.input_box.buffer.value();
        for prompt in &self.prompts {
            let Prompt {
                text, fate, items, ..
            } = prompt;
            let mut runs = view.root.runs.iter().map(|record| record.cause.items());
            let ran_there = items.iter().any(|item| ran_before.contains(item));
            let ran =
                ran_there || runs.any(|of_run| of_run.iter().any(|item| items.contains(item)));
            let is_dropped = self.resynced && *fate == Some(Fate::Dropped);
            let is_accounted_for = prompt.told || draft.contains(text) || prompt.is_known();
            ensure(ran || is_accounted_for || is_dropped, || {
                format!("{text} is lost ({fate:?})")
            })?;
            // A cut on its way takes what the phone sends until it lands, and a host stores no
            // session before the first answer of a model.
            let is_unseen = !told.contains(text)
                && (ran_there || self.is_far && self.rewound && !prompt.by_tab);
            let is_shown = shown.contains(text) || self.is_left(text) || is_unseen;
            ensure(!ran || fate.is_some() || self.compacted || is_shown, || {
                format!("{text} ran and has no bubble: shown {shown:?}, told {told:?}")
            })?;
        }
        Ok(())
    }
}
