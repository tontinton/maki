//! What the agents of the tab's sessions said, as an observer hears it ahead of their
//! hosts. So the world knows by itself what a session must have in its file and what not,
//! once all is at rest.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::slice;

use maki_agent::session::tool_use_ids;
use maki_agent::{AgentEvent, Envelope, SubagentInfo};
use maki_protocol::SessionView;
use maki_providers::{Message, TokenUsage};
use maki_server::testing::sessions::{Checked, Held, ensure, handed, settles};
use maki_storage::id::MakiId;
use maki_storage::sessions::{StoredSubagent, StoredTokenUsage};
use serde_json::{Value, to_value};

use super::desk::{Words, message_words};
use crate::AppSession;

pub(super) type Ids = Vec<String>;

/// By model. No two turns have as many input tokens, so a sum tells what is in it.
type Spent = HashMap<String, StoredTokenUsage>;

pub(super) fn ids_of(messages: &[Message]) -> Ids {
    let ids = messages.iter().filter_map(|it| it.message_id.clone());
    ids.collect()
}

struct Task {
    name: String,
    under: Option<String>,
    is_over: bool,
}

/// A session since its host opened it.
#[derive(Default)]
struct Story {
    /// Which of the sessions it is that the process opened.
    nth: usize,
    /// Every transcript it had, the first one as it opened.
    transcripts: Vec<Ids>,
    /// What it had spent as it opened and after each turn.
    spent: Vec<Spent>,
    /// What each call answered first. One that moved keeps its receipt.
    outputs: HashMap<String, Value>,
    tasks: HashMap<String, Task>,
    /// What its file and its archive must have between them.
    held: Held,
    /// Every call and task it had or heard of. It has no others.
    known: HashSet<String>,
    /// The words of each message, and the task or the call each call ran under.
    words: HashMap<String, Words>,
    owners: HashMap<String, String>,
    /// The rewinds a client asked for that have yet to cut. What a run says until then is in
    /// no archive, see decision 36.
    rewinds: usize,
    /// It said its last word. What a call it moved says since reaches nobody but the world.
    is_closed: bool,
    /// The turns it told of since. The ledger may still have had them as the host closed it.
    late: Vec<TokenUsage>,
}

/// What is never in a session again.
#[derive(Default)]
struct Gone {
    /// The calls and the tasks a rewind cut, with all that ran under those, and the calls
    /// of a deleted task.
    cut: HashSet<String>,
    /// The tasks the user deleted. The call that opened one stays in the chat.
    deleted: HashSet<String>,
    /// Those of them that a host which hangs need not know of.
    unheard: HashSet<String>,
}

impl Gone {
    fn has_task(&self, id: &str) -> bool {
        self.cut.contains(id) || self.deleted.contains(id)
    }

    /// Nothing of it came back.
    fn check(&self, stored: &AppSession) -> Checked {
        let calls = stored.tool_outputs().keys();
        let calls = calls.chain(&stored.meta.pending_background);
        let answers = stored.messages().iter().filter_map(settles);
        let calls = calls.chain(answers).filter(|id| self.cut.contains(*id));
        let tasks = tasks_in(stored).filter(|id| self.has_task(id));
        let back: Vec<_> = calls.chain(tasks).collect();
        ensure(back.is_empty(), || {
            format!("{back:?} was cut or deleted, and is back")
        })
    }
}

/// All that a document keeps by calls and tasks.
fn kept_in(session: &AppSession) -> impl Iterator<Item = &String> {
    tasks_in(session).chain(session.tool_outputs().keys())
}

fn tasks_in(session: &AppSession) -> impl Iterator<Item = &String> {
    let listed = session.subagents().iter().map(|listed| &listed.tool_use_id);
    listed.chain(session.subagent_messages().keys())
}

#[derive(Default)]
pub(super) struct Overheard {
    stories: HashMap<MakiId, Story>,
    gone: Gone,
    /// The turns somebody told of or that are in a file already.
    billed: RefCell<HashSet<u64>>,
}

impl Story {
    /// Adds the tasks and the calls that ran under `calls`.
    fn add_what_ran_under(&self, calls: &mut HashSet<String>) {
        let mut before = 0;
        while calls.len() > before {
            before = calls.len();
            let under = self.owners.iter();
            let under = under.filter(|(_, owner)| calls.contains(*owner));
            let under: Ids = under.map(|(id, _)| id.clone()).collect();
            calls.extend(under);
        }
    }

    fn note_tasks_of(&mut self, had: &AppSession) {
        for listed in had.subagents() {
            let id = &listed.tool_use_id;
            let owner = listed.parent_call.clone();
            self.owners.extend(owner.map(|call| (id.clone(), call)));
            let said = had.subagent_messages().get(id);
            let calls = said.iter().flat_map(|said| said.iter());
            let calls = calls.flat_map(tool_use_ids);
            self.owners.extend(calls.map(|call| (call, id.clone())));
        }
    }

    fn note_words(&mut self, messages: &[Message]) {
        for message in messages {
            let id = message.message_id.clone();
            self.words.extend(id.map(|id| (id, message_words(message))));
        }
    }

    /// The event leaves something in the file besides the transcript, unless it is of what
    /// is `gone`.
    fn note_work(&mut self, envelope: &Envelope, gone: &mut Gone) {
        let owner = envelope.subagent.as_ref();
        if let Some(info) = owner {
            self.note_task(info, gone);
        }
        match &envelope.event {
            AgentEvent::ToolDone(done) => {
                self.known.insert(done.id.clone());
                if let Some(info) = owner {
                    let task = info.parent_tool_use_id.clone();
                    self.owners.insert(done.id.clone(), task.clone());
                    if gone.has_task(&task) {
                        gone.cut.insert(done.id.clone());
                    }
                }
                if !gone.cut.contains(&done.id) {
                    self.held.outputs.insert(done.id.clone());
                    let output = to_value(&done.output).unwrap_or_default();
                    self.outputs.entry(done.id.clone()).or_insert(output);
                }
            }
            AgentEvent::SubagentHistory { tool_use_id, .. } if !gone.has_task(tool_use_id) => {
                self.held.transcripts.insert(tool_use_id.clone());
                if let Some(task) = self.tasks.get_mut(tool_use_id) {
                    task.is_over = true;
                }
            }
            _ => {}
        }
    }

    fn note_task(&mut self, info: &SubagentInfo, gone: &mut Gone) {
        let id = &info.parent_tool_use_id;
        self.known.insert(id.clone());
        let owner = info.parent_call.clone();
        self.owners.extend(owner.map(|call| (id.clone(), call)));
        if self
            .owners
            .get(id)
            .is_some_and(|call| gone.cut.contains(call))
        {
            gone.cut.insert(id.clone());
        }
        if !gone.has_task(id) {
            self.held.subagents.insert(id.clone());
            self.tasks.entry(id.clone()).or_insert_with(|| Task {
                name: info.name.clone(),
                under: info.parent_call.clone(),
                is_over: false,
            });
        }
    }

    fn note_transcript(&mut self, event: &AgentEvent, gone: &mut Gone) {
        let mut now = self.transcripts.last().cloned().unwrap_or_default();
        match event {
            AgentEvent::HistoryAppended { message } => {
                self.note_words(slice::from_ref(message));
                // A result that waited can land before the first client is told of the session.
                let id = message.message_id.clone();
                let is_news = id.as_ref().is_some_and(|id| !now.contains(id));
                now.extend(id.filter(|_| is_news));
            }
            AgentEvent::HistoryReplaced { messages } => {
                self.note_words(messages);
                now = ids_of(messages);
            }
            AgentEvent::HistoryCut { keep_through, .. } => {
                self.rewinds = self.rewinds.saturating_sub(1);
                let last = keep_through.as_ref();
                let kept = last.and_then(|last| now.iter().position(|id| id == last));
                let cut = now.split_off(kept.map_or(0, |at| at + 1));
                let words = cut.iter().filter_map(|id| self.words.get(id));
                let mut calls: HashSet<String> = words.flatten().cloned().collect();
                if now.is_empty() {
                    // No summary is left that knew of a call.
                    calls.extend(self.words.values().flatten().cloned());
                }
                self.add_what_ran_under(&mut calls);
                self.tasks.retain(|id, _| !calls.contains(id));
                if now.is_empty() {
                    self.held = self.beside_the_chat();
                }
                gone.cut.extend(calls);
            }
            AgentEvent::RewindMissed => {
                self.rewinds = self.rewinds.saturating_sub(1);
                return;
            }
            _ => return,
        }
        if self.rewinds == 0 {
            self.held.messages.extend(now.iter().cloned());
        }
        self.transcripts.push(now);
    }

    /// What is left once a rewind took the file and its archive: the sessions plugins opened
    /// in this process. Only the file had those of an earlier one.
    fn beside_the_chat(&self) -> Held {
        let over = self.tasks.iter().filter(|(_, task)| task.is_over);
        let is_of_a_task = |call: &&String| {
            let owner = self.owners.get(*call);
            owner.is_some_and(|owner| self.tasks.contains_key(owner))
        };
        Held {
            messages: HashSet::new(),
            outputs: self.outputs.keys().filter(is_of_a_task).cloned().collect(),
            transcripts: over.map(|(id, _)| id.clone()).collect(),
            subagents: self.tasks.keys().cloned().collect(),
        }
    }

    /// The document has what the session said, and all that hangs off its calls.
    fn check(&self, stored: &AppSession, gone: &Gone) -> Checked {
        let (ids, told) = (ids_of(stored.messages()), self.transcripts.last());
        ensure(Some(&ids) == told, || {
            format!("the document has the messages {ids:?}, and the agent said {told:?}")
        })?;
        let named: HashSet<String> = stored.messages().iter().flat_map(tool_use_ids).collect();
        for call in &named {
            let Some(output) = self.outputs.get(call) else {
                continue;
            };
            let kept = stored.tool_outputs().get(call).map(to_value);
            let is_kept = kept.is_some_and(|kept| kept.is_ok_and(|kept| kept == *output));
            ensure(is_kept, || format!("the output of {call} is not stored"))?;
        }
        for (id, task) in &self.tasks {
            let mut listed = stored.subagents().iter();
            let listed = listed.find(|listed| listed.tool_use_id == *id);
            let is_named = named.contains(task.under.as_ref().unwrap_or(id));
            ensure(listed.is_some() || !is_named, || {
                format!("the task {id} is not listed")
            })?;
            if let Some(listed) = listed {
                task.check(listed, stored)?;
            }
        }
        let foreign = kept_in(stored).find(|id| !self.known.contains(*id));
        ensure(foreign.is_none(), || {
            format!("{foreign:?} is of another session")
        })?;
        gone.check(stored)
    }
}

impl Task {
    fn check(&self, listed: &StoredSubagent, stored: &AppSession) -> Checked {
        let id = &listed.tool_use_id;
        let is_told = listed.name == self.name && listed.parent_call == self.under;
        ensure(is_told, || format!("the task {id} is stored as {listed:?}"))?;
        if !self.is_over {
            return Ok(());
        }
        ensure(listed.ended_at.is_some(), || {
            format!("the task {id} is over and stored as at work")
        })?;
        let transcript = stored.subagent_messages().get(id).map(|kept| kept.to_vec());
        ensure(transcript == handed(id), || {
            format!("the transcript of the task {id} is not stored")
        })
    }
}

impl Overheard {
    /// The process opened the session `id` as its `nth`, and its clients were told `view`. It
    /// `had` all that, and its file and its archive have `held`.
    pub(super) fn took(
        &mut self,
        (nth, id): (usize, MakiId),
        view: &SessionView,
        had: Option<&AppSession>,
        held: Held,
    ) {
        let told = view.root.transcript.iter();
        let told: Vec<_> = told.map(|told| (*told.message).clone()).collect();
        let mut story = Story {
            nth,
            transcripts: vec![ids_of(&told)],
            spent: vec![
                had.map(|had| had.usage_by_spec().clone())
                    .unwrap_or_default(),
            ],
            held,
            known: had.into_iter().flat_map(kept_in).cloned().collect(),
            ..Story::default()
        };
        story.note_words(&told);
        if let Some(had) = had {
            story.note_tasks_of(had);
        }
        self.stories.insert(id, story);
    }

    /// Another process numbers its sessions anew.
    pub(super) fn start_over(&mut self) {
        self.stories.clear();
    }

    /// Every host did all it was asked for.
    pub(super) fn has_rested(&mut self) {
        self.gone.unheard.clear();
    }

    /// Every word its transcript had since.
    pub(super) fn said(&self, session: MakiId) -> impl Iterator<Item = &String> {
        self.stories[&session].words.values().flatten()
    }

    pub(super) fn is_empty(&self, session: MakiId) -> bool {
        let last = self.stories[&session].transcripts.last();
        last.is_none_or(Vec::is_empty)
    }

    /// The process died and its last writes with it, so `session` may have again what was
    /// gone.
    pub(super) fn is_back(&mut self, session: &AppSession) {
        let kept = kept_in(session).chain(&session.meta.pending_background);
        // A result lists its task by itself, also if the file never got the call.
        let answered = session.messages().iter().filter_map(Message::answered);
        let kept = kept.chain(answered.map(|settled| &settled.task));
        let kept: HashSet<&String> = kept.collect();
        self.gone.cut.retain(|id| !kept.contains(id));
        let marked = &session.meta.forgotten_tasks;
        self.gone
            .deleted
            .retain(|id| marked.contains(id) || !kept.contains(id));
    }

    pub(super) fn is_deleted(&self, task: &str) -> bool {
        self.gone.deleted.contains(task)
    }

    /// How many transcripts and bills `session` had since the tab took it, the first ones as
    /// it opened.
    pub(super) fn moments(&self, session: MakiId) -> (usize, usize) {
        let story = &self.stories[&session];
        (story.transcripts.len(), story.spent.len())
    }

    /// Whether something happened that is no setting of the user.
    pub(super) fn is_changed(&self, session: MakiId) -> bool {
        self.moments(session) != (1, 1) || !self.stories[&session].tasks.is_empty()
    }

    /// A rewind may wait for the run it cuts to stop. A refused one does so for good.
    pub(super) fn is_rewinding(&self, session: MakiId) -> bool {
        self.stories[&session].rewinds > 0
    }

    pub(super) fn rewind_asked(&mut self, session: MakiId) {
        if let Some(story) = self.stories.get_mut(&session) {
            story.rewinds += 1;
        }
    }

    /// The user deleted `task`. What ran nested in it is a task of its own, also if that was
    /// in an earlier process, and stays.
    pub(super) fn deleted(&mut self, session: MakiId, task: &str) {
        self.gone.deleted.insert(task.to_owned());
        self.gone.unheard.insert(task.to_owned());
        if let Some(story) = self.stories.get_mut(&session) {
            story.tasks.remove(task);
            let made = story.owners.iter().filter(|(_, owner)| *owner == task);
            let made = made.filter(|(id, _)| !story.held.subagents.contains(*id));
            self.gone.cut.extend(made.map(|(id, _)| id.clone()));
        }
    }

    /// One event of the agent of the session `id`, which the process opened as its `nth`.
    pub(super) fn note(&mut self, (nth, id): (usize, MakiId), envelope: &Envelope) {
        let story = self.stories.get_mut(&id).filter(|story| story.nth == nth);
        let Some(story) = story else {
            return;
        };
        if story.is_closed {
            if let AgentEvent::TurnComplete(turn) = &envelope.event {
                story.late.push(turn.usage);
            }
            return;
        }
        story.is_closed = envelope.closes_stream();
        if let AgentEvent::TurnComplete(turn) = &envelope.event {
            let mut spent = story.spent.last().cloned().unwrap_or_default();
            let model = format!("{}/{}", turn.provider, turn.model);
            let cost = (turn.cost, turn.subsidised_list_cost);
            *spent.entry(model).or_default() +=
                turn.usage.billed_with_subsidised_list_cost(cost.0, cost.1);
            story.spent.push(spent);
            self.billed.get_mut().insert(turn.usage.input);
        }
        story.note_work(envelope, &mut self.gone);
        if envelope.subagent.is_none() {
            story.note_transcript(&envelope.event, &mut self.gone);
        }
    }

    /// `stored` is what its agent told so far, and nothing it took back.
    pub(super) fn check(&self, stored: &AppSession) -> Checked {
        let story = &self.stories[&stored.id];
        story.check(stored, &self.gone)?;
        let (spent, told) = (stored.usage_by_spec(), story.spent.last());
        ensure(Some(spent) == told, || {
            format!("billed {spent:?}, and the agent told {told:?}")
        })
    }

    /// The same for one that ended. Its last turns can be `untold`, as the end cut them.
    pub(super) fn check_ended(&self, stored: &AppSession, untold: Vec<TokenUsage>) -> Checked {
        let story = &self.stories[&stored.id];
        story.check(stored, &self.gone)?;
        let mut told = story.spent.last().cloned().unwrap_or_default();
        for turn in untold {
            if self.billed.borrow_mut().insert(turn.input) {
                *told.entry(stored.model.clone()).or_default() += turn.billed(turn.cost);
            }
        }
        let spent = stored.usage_by_spec();
        let late = story.late.iter().scan(told.clone(), |told, turn| {
            *told.entry(stored.model.clone()).or_default() += turn.billed(turn.cost);
            Some(told.clone())
        });
        let is_told = *spent == told || late.into_iter().any(|told| *spent == told);
        ensure(is_told, || {
            format!("billed {spent:?}, and its models spent {told:?}")
        })
    }

    /// One whose host did nothing any more. Its agent said and spent things nobody heard
    /// of. What a cut took only the host can tell.
    pub(super) fn check_hung(&self, stored: &AppSession, least: (usize, usize)) -> Checked {
        let story = &self.stories[&stored.id];
        let (ids, had) = (ids_of(stored.messages()), &story.transcripts[least.0 - 1..]);
        ensure(had.contains(&ids), || {
            format!("the document has {ids:?}, and since then the session had {had:?}")
        })?;
        let heard = self.gone.deleted.difference(&self.gone.unheard);
        let heard: HashSet<&String> = heard.collect();
        let deleted = tasks_in(stored).find(|id| heard.contains(id));
        ensure(deleted.is_none(), || format!("{deleted:?} was deleted"))?;
        let told = story
            .spent
            .last()
            .map_or(0, |spent| spent.values().map(|row| row.input).sum());
        let billed = stored.token_usage.input;
        ensure(told <= billed, || {
            format!("billed {billed}, and its models spent {told}")
        })
    }

    /// What the file and the archive of a session have between them once all is written:
    /// all it was, but for what was taken back.
    pub(super) fn held(&self, id: MakiId) -> Held {
        let held = &self.stories[&id].held;
        let is_kept = |id: &&String| !self.gone.cut.contains(*id);
        let is_kept_task = |id: &&String| !self.gone.has_task(id);
        Held {
            messages: held.messages.clone(),
            outputs: held.outputs.iter().filter(is_kept).cloned().collect(),
            transcripts: held
                .transcripts
                .iter()
                .filter(is_kept_task)
                .cloned()
                .collect(),
            subagents: held
                .subagents
                .iter()
                .filter(is_kept_task)
                .cloned()
                .collect(),
        }
    }

    /// `stored` is what the session was at one time since, the transcript no older than
    /// `least` of [`Self::moments`].
    pub(super) fn check_was(&self, stored: &AppSession, least: (usize, usize)) -> Checked {
        let story = &self.stories[&stored.id];
        let (ids, spent) = (ids_of(stored.messages()), stored.usage_by_spec());
        let had = &story.transcripts[least.0 - 1..];
        ensure(had.contains(&ids), || {
            format!("the file has {ids:?}, and since then the session had {had:?}")
        })?;
        let had = &story.spent[least.1 - 1..];
        ensure(had.contains(spent), || {
            format!("the file is billed {spent:?}, and since then it was {had:?}")
        })
    }

    /// Whether the session had no message at some time since the transcript `least`.
    pub(super) fn was_empty(&self, id: MakiId, least: usize) -> bool {
        let story = &self.stories[&id];
        story.transcripts[least - 1..].iter().any(Vec::is_empty)
    }
}
