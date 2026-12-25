//! What the agents of the tab's sessions said, by the envelopes the tab's stream has. It
//! tells which transcripts a session had, and what of it the tab cannot store as its
//! host does, see [`Accepted`].

use std::collections::{HashMap, HashSet};
use std::slice;

use maki_agent::{AgentEvent, Envelope, RunOrigin, SessionMailbox};
use maki_protocol::{SessionView, ToolCallId};
use maki_providers::Message;
use maki_storage::id::MakiId;

use super::shadow::Accepted;
use super::world::{Words, message_words, words_of};
use crate::AppSession;
use crate::app::App;

const NO_BILL: &str = "every session gets a bill as the tab takes it";

pub(super) type Ids = Vec<String>;

pub(super) fn ids_of(messages: &[Message]) -> Ids {
    let ids = messages.iter().filter_map(|it| it.message_id.clone());
    ids.collect()
}

#[derive(Default)]
pub(super) struct Overheard {
    /// All of it so far but what is of one session alone.
    may: Accepted,
    /// The sessions of this process, each by the first run it has.
    sessions: Vec<(u64, MakiId)>,
    /// Every transcript a session had since the tab took it.
    transcripts: HashMap<MakiId, Vec<Ids>>,
    /// The runs through this one the user cut, by the number the tab gives them.
    cut_through: Option<u64>,
    /// What each run that started was about.
    pub(super) started: HashSet<String>,
    /// What each session spent by model, before the tab took it and since.
    bills: HashMap<MakiId, AppSession>,
    /// The sessions the tab left at work, which spent more than it heard of.
    spent_apart: HashSet<MakiId>,
    /// Every task that spoke, and those that ended.
    tasks: HashSet<String>,
    over: HashSet<String>,
    /// A client asked for a rewind that has yet to cut. What a run says until then is in no
    /// archive, see decision 36.
    is_rewinding: bool,
    /// The transcript lost turns to a rewind last, and not to a compaction.
    is_rewound: bool,
    /// The words of each message, and the task or the call each call ran under.
    words: HashMap<String, Words>,
    owners: HashMap<String, String>,
    /// All a rewind to nothing took, file and archive too: the messages, what they said,
    /// the calls and the tasks.
    erased: HashSet<String>,
    /// What a cut call said since and what a deleted task did, which the host drops.
    dropped: HashSet<String>,
}

/// What the event leaves in a session file besides the transcript, by the calls.
fn kept_of(envelope: &Envelope) -> Ids {
    let owner = envelope.subagent.iter();
    let owner = owner.map(|info| info.parent_tool_use_id.clone());
    let said = match &envelope.event {
        AgentEvent::ToolDone(done) => Some(done.id.clone()),
        AgentEvent::SubagentHistory { tool_use_id, .. } => Some(tool_use_id.clone()),
        _ => None,
    };
    owner.chain(said).collect()
}

/// Whether the tab heard that the task or the call `id` is over.
fn has_heard_end(view: &SessionView, id: &str) -> bool {
    let mut tasks = view.subagents.values();
    let call = view.root.calls.get(&ToolCallId(id.to_owned()));
    call.is_some_and(|state| state.call.ended_at.is_some())
        || tasks.any(|it| it.origin.parent_tool_call.0 == id && it.ended.is_some())
}

/// Adds the tasks and the calls that ran under `calls`.
fn add_what_ran_under(calls: &mut HashSet<String>, owners: &HashMap<String, String>) {
    let mut before = 0;
    while calls.len() > before {
        before = calls.len();
        let under = owners.iter().filter(|(_, owner)| calls.contains(*owner));
        let under: Ids = under.map(|(id, _)| id.clone()).collect();
        calls.extend(under);
    }
}

impl Overheard {
    /// The tab goes on with `session`, whose first run is `runs_from`. The recorder has
    /// it as `host`, and its file as `stored`.
    pub(super) fn took(
        &mut self,
        runs_from: u64,
        session: &AppSession,
        host: Option<&AppSession>,
        stored: Option<&AppSession>,
    ) {
        self.sessions.push((runs_from, session.id));
        self.note_words(session.messages());
        let ids = ids_of(session.messages());
        if let Some(stored) = stored {
            // What only the open put there is in no file yet, and an archive has a file as
            // it was found (D11).
            let stored = ids_of(stored.messages());
            let repaired = ids.iter().filter(|id| !stored.contains(id));
            self.erased.extend(repaired.cloned());
        }
        if let Some(host) = host {
            let listed = host.subagents().iter().map(|listed| &listed.tool_use_id);
            let unfinished = listed.filter(|id| !host.subagent_messages().contains_key(*id));
            let unfinished: HashSet<String> = unfinished.cloned().collect();
            let made = self.made_by(&unfinished);
            self.may.cut.extend(made);
            self.may.unfinished.extend(unfinished);
        }
        self.transcripts.insert(session.id, vec![ids]);
        let mut bill = AppSession::new(&session.model, &session.cwd);
        let spent = host.unwrap_or(session).usage_by_spec();
        bill.usage_by_spec_mut().clone_from(spent);
        self.bills.insert(session.id, bill);
    }

    /// Another process numbers its runs anew.
    pub(super) fn start_over(&mut self) {
        self.cut_through = None;
        self.sessions.clear();
        self.transcripts.clear();
    }

    /// Every transcript `session` had since the tab took it, the first one as it opened.
    pub(super) fn transcripts(&self, session: MakiId) -> &[Ids] {
        &self.transcripts[&session]
    }

    /// A session without a message to its name, only with what `session` spent by model.
    pub(super) fn bill(&self, session: MakiId) -> &AppSession {
        &self.bills[&session]
    }

    pub(super) fn accepted(&self, session: MakiId) -> Accepted {
        Accepted {
            is_left: self.spent_apart.contains(&session),
            ..self.may.clone()
        }
    }

    /// Whether neither the file of the recorder nor its archive has to have `id`.
    pub(super) fn may_lack(&self, id: &str) -> bool {
        self.erased.contains(id) || self.dropped.contains(id)
    }

    pub(super) fn rewind_asked(&mut self) {
        self.is_rewinding = true;
    }

    /// The tab left its session, or hears of a run the user cut, and draws nothing more of
    /// it.
    pub(super) fn leaves(&mut self, view: &SessionView) {
        self.miss_undrawn(view);
    }

    /// `session` had something still to come as the tab left.
    pub(super) fn left_at_work(&mut self, session: MakiId) {
        self.spent_apart.insert(session);
    }

    /// The user cut the runs through this one, or asked for a rewind.
    pub(super) fn cut(&mut self, through: u64, view: &SessionView) {
        self.cut_through = self.cut_through.max(Some(through));
        self.miss_undrawn(view);
    }

    /// The tab is about to take over a transcript that lost turns. If a prompt landed
    /// since a rewind took them, that looks like a compaction to the tab, which takes what
    /// a plugin finished beside the chat.
    pub(super) fn lose_turns(&mut self, view: &SessionView) {
        self.miss_undrawn(view);
        if self.is_rewound {
            let mut over = self.over.clone();
            add_what_ran_under(&mut over, &self.owners);
            self.may.unfollowed.extend(over);
        }
    }

    /// The tab lets go of what it has not drawn yet of the tasks: of a run that is cut, or
    /// since the transcript lost turns and nothing the tab knows names them.
    fn miss_undrawn(&mut self, view: &SessionView) {
        let tasks = view.subagents.values();
        let tasks = tasks.map(|it| &it.origin.parent_tool_call.0);
        let threads = view.children.values();
        let calls = threads.flat_map(|thread| thread.calls.keys().map(|call| &call.0));
        let drawn: HashSet<&String> = tasks.chain(calls).collect();
        let known = self.tasks.iter().chain(self.owners.keys());
        let undrawn = known.filter(|id| !drawn.contains(id));
        self.may.unfollowed.extend(undrawn.cloned());
    }

    /// The calls of `tasks`, and all that ran under those.
    fn made_by(&self, tasks: &HashSet<String>) -> HashSet<String> {
        let mut made = tasks.clone();
        add_what_ran_under(&mut made, &self.owners);
        &made - tasks
    }

    /// The user deleted `task`. The host drops it once it heard its transcript.
    pub(super) fn deleted(&mut self, task: &str) {
        let made = self.made_by(&HashSet::from([task.to_owned()]));
        self.dropped.insert(task.to_owned());
        self.dropped.extend(made.iter().cloned());
        self.may.cut.extend(made);
    }

    /// One event of an agent. `is_missed` if the tab does not store what it leaves.
    /// `is_of_tab` unless it is of a session the tab left. `tab` is as it was until then.
    pub(super) fn note(
        &mut self,
        envelope: &Envelope,
        tab: &App,
        is_of_tab: bool,
        is_missed: bool,
    ) {
        let mut newest_first = self.sessions.iter().rev();
        let session = newest_first.find(|(from, _)| *from <= envelope.run_id);
        let Some((_, session)) = session.copied() else {
            return;
        };
        if !is_of_tab {
            self.left_at_work(session);
        }
        if let AgentEvent::TurnComplete(turn) = &envelope.event {
            let cost = (turn.cost, turn.subsidised_list_cost);
            let billed = turn.usage.billed_with_subsidised_list_cost(cost.0, cost.1);
            let bill = self.bills.get_mut(&session);
            bill.expect(NO_BILL)
                .add_model_usage(&turn.model, &turn.provider, billed);
        }
        let kept = kept_of(envelope);
        if !is_of_tab || is_missed || Some(envelope.run_id) <= self.cut_through {
            self.may.unfollowed.extend(kept.iter().cloned());
        }
        if let Some(info) = &envelope.subagent {
            let task = &info.parent_tool_use_id;
            self.tasks.insert(task.clone());
            let made = kept.iter().filter(|id| *id != task);
            self.owners
                .extend(made.map(|id| (id.clone(), task.clone())));
            let under = info.parent_call.clone();
            self.owners.extend(under.map(|call| (task.clone(), call)));
        }
        if kept.iter().any(|id| self.may.cut.contains(id)) {
            self.dropped.extend(kept);
        }
        if let AgentEvent::MovedCallEnded { id, .. }
        | AgentEvent::SubagentHistory {
            tool_use_id: id, ..
        } = &envelope.event
        {
            self.over.insert(id.clone());
        }
        if envelope.subagent.is_none() {
            self.note_transcript(session, &envelope.event, tab);
        }
    }

    fn note_transcript(&mut self, session: MakiId, event: &AgentEvent, tab: &App) {
        let told = self.transcripts.get(&session).and_then(|told| told.last());
        let mut now = told.cloned().unwrap_or_default();
        match event {
            AgentEvent::HistoryAppended { message } => {
                self.note_words(slice::from_ref(message));
                if self.is_rewinding {
                    self.dropped.extend(message.message_id.clone());
                }
                now.extend(message.message_id.clone());
            }
            AgentEvent::HistoryReplaced { messages } => {
                self.note_words(messages);
                self.is_rewound = false;
                let held = ids_of(tab.state.session.messages());
                let unseen = now.iter().filter(|id| !held.contains(id));
                let unseen = unseen.filter_map(|id| self.words.get(id)).flatten();
                self.may.ended_first.extend(unseen.cloned());
                now = ids_of(messages);
                let Accepted {
                    summed_up,
                    ended_first,
                    ..
                } = &mut self.may;
                summed_up.extend(self.tasks.iter().cloned());
                let unheard = self.over.iter().filter(|id| !has_heard_end(tab.told(), id));
                ended_first.extend(unheard.cloned());
                add_what_ran_under(ended_first, &self.owners);
            }
            AgentEvent::HistoryCut { keep_through, .. } => {
                self.is_rewound = true;
                self.is_rewinding = false;
                let last = keep_through.as_ref();
                let kept = last.and_then(|last| now.iter().position(|id| id == last));
                let gone = now.split_off(kept.map_or(0, |at| at + 1));
                let cut = &mut self.may.cut;
                let words = gone.iter().filter_map(|id| self.words.get(id));
                cut.extend(words.flatten().cloned());
                if now.is_empty() {
                    let ever: HashSet<&String> =
                        self.transcripts[&session].iter().flatten().collect();
                    let words = ever.iter().filter_map(|id| self.words.get(*id));
                    let mut gone: HashSet<String> = words.flatten().cloned().collect();
                    // A call of the process before can be known by its receipt alone.
                    let mailbox = tab.mailbox.iter().filter(|it| it.session_id() == session);
                    gone.extend(mailbox.flat_map(SessionMailbox::unsettled));
                    add_what_ran_under(&mut gone, &self.owners);
                    cut.extend(gone.iter().cloned());
                    self.erased.extend(gone);
                    self.erased.extend(ever.into_iter().cloned());
                }
                add_what_ran_under(cut, &self.owners);
            }
            AgentEvent::RunStarted {
                origin: RunOrigin::Prompt { text, .. },
            } => {
                self.started.extend(words_of(text));
                return;
            }
            AgentEvent::RewindMissed => {
                self.is_rewinding = false;
                return;
            }
            _ => return,
        }
        if !matches!(event, AgentEvent::HistoryAppended { .. }) {
            // The tab prunes, and nothing leads it to the calls of a task whose transcript
            // it dropped, even if the call that opened the task stays.
            add_what_ran_under(&mut self.may.unfollowed, &self.owners);
        }
        self.transcripts.entry(session).or_default().push(now);
    }

    fn note_words(&mut self, messages: &[Message]) {
        for message in messages {
            let id = message.message_id.clone();
            let words = message_words(message);
            self.words.extend(id.map(|id| (id, words)));
        }
    }
}
