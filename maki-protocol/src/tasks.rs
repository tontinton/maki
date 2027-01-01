//! The tasks of a session, as `/tasks` lists them. What counts as one, how it is called and
//! how it does is decided here alone, from the fold, for the host that answers plugins and for
//! a client that shows them.

use std::collections::BTreeMap;
use std::iter::once;

use crate::event::{SessionEvent, Subagent, SubagentStatus, ToolCall, ToolPart, ToolStatus};
use crate::ids::{SessionId, ToolCallId};
use crate::view::SessionView;

const PART_SEP: char = '/';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Working,
    /// A plugin's session is alive but quiet between prompts: neither a spinner
    /// nor "done" would be honest.
    Idle,
    Done,
    Error,
    Cancelled,
}

impl TaskStatus {
    pub fn is_live(self) -> bool {
        matches!(self, Self::Working | Self::Idle)
    }

    fn of_ended(status: &ToolStatus) -> Option<Self> {
        match status {
            ToolStatus::Pending | ToolStatus::Running => None,
            ToolStatus::Done => Some(Self::Done),
            ToolStatus::Error | ToolStatus::Lost => Some(Self::Error),
            ToolStatus::Cancelled => Some(Self::Cancelled),
        }
    }

    /// How `call` ended, `None` while it is at work, on its turn or off it.
    fn of_call(call: &ToolCall) -> Option<Self> {
        Self::of_ended(&call.status).filter(|_| !call.backgrounded)
    }
}

/// As plugins read it.
impl From<TaskStatus> for &'static str {
    fn from(status: TaskStatus) -> Self {
        match status {
            TaskStatus::Working => "working",
            TaskStatus::Idle => "idle",
            TaskStatus::Done => "done",
            TaskStatus::Error => "error",
            TaskStatus::Cancelled => "cancelled",
        }
    }
}

/// Who a task answers to once it is off the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOwner {
    Plugin(String),
    /// The plugin that registered this tool, or the tool itself if none did. No event says
    /// which, so whoever has the tools looks it up.
    Tool(String),
}

/// A subagent, a call that moved to the background, or one part of such a call.
#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    /// The call it runs, or the session a plugin opened by itself.
    pub call: ToolCallId,
    /// The `ToolPart::id` of a part, which has no run of its own: to stop it is to
    /// stop its call.
    pub part: Option<String>,
    /// The subagent that made the call, `None` for the session.
    pub thread: Option<SessionId>,
    pub name: String,
    pub status: TaskStatus,
    /// `None` for a subagent that goes with its turn.
    pub owner: Option<TaskOwner>,
    /// The tool of the call, `None` for a session a plugin opened by itself, and for
    /// a part.
    pub tool: Option<String>,
    /// The call it runs under, which is a task itself only once it moved.
    pub parent: Option<ToolCallId>,
    /// Epoch milliseconds. A call that moved counts from its start. `None` for a
    /// task stored before that was recorded.
    pub started_at: Option<u64>,
    /// Epoch milliseconds, `None` while it is live, and where nobody told: a part,
    /// or a task whose process went first.
    pub ended_at: Option<u64>,
    /// What a subagent billed so far, in dollars.
    pub cost: Option<f64>,
}

impl Task {
    /// What `maki.task`, `UiInput::Focus` and `UiAsk::ShowTask` call it.
    pub fn id(&self) -> String {
        match &self.part {
            Some(part) => part_task_id(&self.call.0, part),
            None => self.call.0.clone(),
        }
    }

    /// See [`is_wrapper`]. `all` is the list it is in.
    pub fn is_wrapper(&self, all: &[Self]) -> bool {
        let is_working = |task: &Self| task.status == TaskStatus::Working;
        let children = all
            .iter()
            .filter(|task| self.part.is_none() && task.parent.as_ref() == Some(&self.call));
        is_wrapper(is_working(self), children.map(is_working))
    }

    fn of_moved(thread: Option<&SessionId>, call: &ToolCall, moved_at: u64) -> Self {
        let summary = call.summary.as_deref().unwrap_or_default();
        let name = summary.lines().next().filter(|line| !line.is_empty());
        let ran = call.duration_ms.unwrap_or_default();
        Self {
            call: call.id.clone(),
            part: None,
            thread: thread.cloned(),
            name: name.unwrap_or(&call.tool).to_owned(),
            status: TaskStatus::of_call(call).unwrap_or(TaskStatus::Working),
            owner: Some(TaskOwner::Tool(call.tool.clone())),
            tool: Some(call.tool.clone()),
            parent: None,
            started_at: Some(moved_at.saturating_sub(ran)),
            ended_at: call.ended_at,
            cost: None,
        }
    }

    /// A part of `self`. Its last report travels apart from the result of the call and may
    /// never come, so one that still works ends with its call.
    fn part(&self, part: &ToolPart) -> Self {
        Self {
            part: Some(part.id.clone()),
            name: part.name.clone(),
            status: TaskStatus::of_ended(&part.status).unwrap_or(self.status),
            owner: Some(TaskOwner::Tool(part.tool.clone())),
            tool: None,
            parent: Some(self.call.clone()),
            ended_at: None,
            ..self.clone()
        }
    }
}

pub fn part_task_id(call: &str, part: &str) -> String {
    format!("{call}{PART_SEP}{part}")
}

/// Whether `/tasks` shows the tasks under a task in its place, given which of them work. A call
/// that runs others, like a moved batch, is shown through them, since each one reports to the
/// model on its own. It counts as itself again when it still works but none of them does, like
/// right before its final reply, so no count misses running work.
pub fn is_wrapper(is_working: bool, children: impl IntoIterator<Item = bool>) -> bool {
    let mut children = children.into_iter().peekable();
    children.peek().is_some() && (!is_working || children.any(|is_working| is_working))
}

/// Whether `event` can change which tasks [`SessionView::tasks`] lists or how one does. What
/// they bill goes on without it.
pub fn moves_tasks(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::Subagent(_)
            | SessionEvent::ToolCall { .. }
            | SessionEvent::RunStarted { .. }
            | SessionEvent::RunEnded { .. }
            | SessionEvent::Retry { .. }
            | SessionEvent::HistoryReset { .. }
            | SessionEvent::TaskForgotten { .. }
    )
}

impl SessionView {
    /// The tasks of the session, in the order they started or moved, each part behind its
    /// call. The chat itself, which `maki.task` lists first as `main`, is none.
    ///
    /// What the fold let go of is no task any more: a forgotten one, and a call that moved,
    /// ended and was then cut out of the transcript by a compaction.
    pub fn tasks(&self) -> Vec<Task> {
        let mut opened: BTreeMap<&ToolCallId, &Subagent> = BTreeMap::new();
        for subagent in self.subagents.values() {
            let newest = opened
                .entry(&subagent.origin.parent_tool_call)
                .or_insert(subagent);
            // Ids sort by time, and one that runs goes first.
            if subagent.ended.is_none() || newest.ended.is_some() {
                *newest = subagent;
            }
        }
        let subagents = opened.values();
        let mut tasks: Vec<(u64, Task)> = subagents
            .map(|subagent| (subagent.started_at, self.subagent_task(subagent)))
            .collect();
        let children = self.children.iter();
        let children = children.map(|(child, thread)| (Some(child), thread));
        for (thread, view) in once((None, &self.root)).chain(children) {
            for call in view.calls.values().map(|state| &state.call) {
                let Some(moved_at) = call.moved_at else {
                    continue;
                };
                if self.is_forgotten(&call.id, None) {
                    continue;
                }
                let task = Task::of_moved(thread, call, moved_at);
                let is_left = |part: &&ToolPart| !self.is_forgotten(&call.id, Some(&part.id));
                let parts = call.parts.iter().filter(is_left);
                let parts: Vec<Task> = parts.map(|part| task.part(part)).collect();
                // The subagent of a call is what the call does.
                let is_subagent = thread.is_none() && opened.contains_key(&call.id);
                let whole = (!is_subagent).then_some(task);
                tasks.extend(whole.into_iter().chain(parts).map(|task| (moved_at, task)));
            }
        }
        // Stable, so the parts stay behind their call.
        tasks.sort_by_key(|(at, _)| *at);
        tasks.into_iter().map(|(_, task)| task).collect()
    }

    /// Whether `subagent` runs nothing. One of a call has yet to start, one of a plugin waits for
    /// its first prompt.
    pub fn is_quiet(&self, subagent: &Subagent) -> bool {
        let thread = self.children.get(&subagent.origin.child);
        let last_run = thread.and_then(|thread| thread.runs.last());
        let call = subagent.parent_call.as_ref();
        let is_of_a_call = call.is_some_and(|call| self.root.calls.contains_key(call));
        last_run.map_or(!is_of_a_call, |run| run.ended.is_some())
    }

    fn subagent_task(&self, subagent: &Subagent) -> Task {
        let id = &subagent.origin.parent_tool_call;
        let call = |id: &ToolCallId| Some(&self.root.calls.get(id)?.call);
        let own = call(id);
        let outer = subagent.parent_call.as_ref().and_then(call);
        let moved = [own, outer]
            .into_iter()
            .flatten()
            .find(|call| call.moved_at.is_some());
        let plugin = subagent.plugin.clone().map(TaskOwner::Plugin);
        let owner = match moved {
            Some(call) => plugin.or_else(|| Some(TaskOwner::Tool(call.tool.clone()))),
            None => plugin.filter(|_| own.is_none() && outer.is_none()),
        };
        let live = match owner.is_some() && own.is_none() && self.is_quiet(subagent) {
            true => TaskStatus::Idle,
            false => TaskStatus::Working,
        };
        let by_own = own.and_then(TaskStatus::of_call);
        let over = match subagent.ended.as_ref().map(|end| &end.status) {
            Some(SubagentStatus::Error) => Some(TaskStatus::Error),
            Some(SubagentStatus::Cancelled) => Some(TaskStatus::Cancelled),
            // It closed without a word on how it went, which its call says.
            Some(SubagentStatus::Done) => by_own.or(Some(TaskStatus::Done)),
            // What a call started goes down with one that was stopped or lost. One that ended by
            // itself leaves it to end by itself too.
            None => by_own.or_else(|| {
                let is_down = |call: &&ToolCall| {
                    matches!(call.status, ToolStatus::Cancelled | ToolStatus::Lost)
                };
                TaskStatus::of_call(outer.filter(is_down)?)
            }),
        };
        let ended_at = match &subagent.ended {
            Some(end) => end.ended_at,
            None => own.and_then(|call| call.ended_at),
        };
        let thread = self.children.get(&subagent.origin.child);
        Task {
            call: id.clone(),
            part: None,
            thread: None,
            name: subagent.name.clone(),
            status: over.unwrap_or(live),
            owner,
            tool: own.map(|call| call.tool.clone()),
            parent: subagent.parent_call.clone(),
            started_at: Some(subagent.started_at).filter(|at| *at > 0),
            ended_at,
            cost: thread.and_then(|thread| thread.totals.cost),
        }
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;
    use crate::event::{
        DoneReason, Origin, RunCause, RunOutcome, Sequenced, SessionEvent, SubagentEnd,
    };
    use crate::ids::{MessageId, RunId, Seq};
    use crate::session::SessionTotals;

    const CALL: &str = "toolu_01";
    const OTHER_CALL: &str = "toolu_02";
    const PIECE: &str = "toolu_piece";
    const TOOL: &str = "bash";
    const PLUGIN: &str = "monitor";
    const NAME: &str = "watch the build";
    const SUMMARY: &str = "cargo test\nand more";
    const PART: &str = "1";
    const OTHER_PART: &str = "2";
    const OTHER_PART_ID: &str = "toolu_01/2";
    const RUN: &str = "r-1";
    const AT: u64 = 10_000;
    const RAN: u64 = 4_000;
    const ENDED: u64 = 20_000;
    const COST: f64 = 0.25;

    fn id(call: &str) -> ToolCallId {
        ToolCallId(call.into())
    }

    fn origin(call: &str) -> Origin {
        Origin {
            parent_tool_call: id(call),
            child: SessionId(format!("child of {call}")),
            depth: 1,
        }
    }

    fn fold(events: impl IntoIterator<Item = (Option<Origin>, SessionEvent)>) -> SessionView {
        let mut view = SessionView::default();
        for (origin, event) in events {
            view.apply(&Sequenced {
                seq: Seq(0),
                origin,
                by: None,
                event,
            });
        }
        view
    }

    fn call(id: &str, status: ToolStatus) -> ToolCall {
        ToolCall {
            id: self::id(id),
            tool: TOOL.into(),
            status,
            summary: Some(SUMMARY.into()),
            raw_input: None,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: false,
            parts: Vec::new(),
            output: None,
            header: None,
            duration_ms: Some(RAN),
            moved_at: None,
            ended_at: None,
        }
    }

    fn moved(id: &str, at: u64) -> ToolCall {
        ToolCall {
            backgrounded: true,
            moved_at: Some(at),
            ..call(id, ToolStatus::Running)
        }
    }

    fn over(status: ToolStatus) -> ToolCall {
        ToolCall {
            moved_at: Some(AT),
            ended_at: Some(ENDED),
            ..call(CALL, status)
        }
    }

    fn part(id: &str, status: ToolStatus) -> ToolPart {
        ToolPart {
            id: id.into(),
            name: NAME.into(),
            tool: TOOL.into(),
            status,
        }
    }

    fn told(call: ToolCall) -> (Option<Origin>, SessionEvent) {
        (None, SessionEvent::ToolCall { call })
    }

    fn subagent(
        call: &str,
        under: Option<&str>,
        ended: Option<SubagentStatus>,
    ) -> (Option<Origin>, SessionEvent) {
        let ended = ended.map(|status| SubagentEnd {
            status,
            summary: None,
            error: None,
            ended_at: Some(ENDED),
        });
        let event = SessionEvent::Subagent(Subagent {
            origin: origin(call),
            name: NAME.into(),
            prompt: None,
            model: None,
            parent_call: under.map(id),
            options: None,
            started_at: AT,
            context_tokens: None,
            ended,
            plugin: Some(PLUGIN.into()),
        });
        (None, event)
    }

    fn run_began(call: &str) -> (Option<Origin>, SessionEvent) {
        let event = SessionEvent::RunStarted {
            run: RunId(RUN.into()),
            cause: RunCause::Wake,
        };
        (Some(origin(call)), event)
    }

    fn run_ended(call: &str) -> (Option<Origin>, SessionEvent) {
        let event = SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome: RunOutcome::Done {
                reason: DoneReason::EndTurn,
                num_turns: 1,
            },
            spent: SessionTotals::default(),
        };
        (Some(origin(call)), event)
    }

    fn statuses(view: &SessionView) -> Vec<(String, TaskStatus)> {
        let tasks = view.tasks().into_iter();
        tasks.map(|task| (task.id(), task.status)).collect()
    }

    #[test]
    fn a_moved_call_is_a_task_from_its_start() {
        let foreground = told(call(OTHER_CALL, ToolStatus::Running));
        let view = fold([foreground, told(moved(CALL, AT))]);
        let expected = Task {
            call: id(CALL),
            part: None,
            thread: None,
            name: "cargo test".into(),
            status: TaskStatus::Working,
            owner: Some(TaskOwner::Tool(TOOL.into())),
            tool: Some(TOOL.into()),
            parent: None,
            started_at: Some(AT - RAN),
            ended_at: None,
            cost: None,
        };
        assert_eq!(view.tasks(), [expected]);
    }

    /// Its call runs in the turn, and so does it.
    #[test]
    fn a_subagent_of_the_turn_has_no_owner() {
        let totals = SessionTotals {
            cost: Some(COST),
            ..SessionTotals::default()
        };
        let billed = SessionEvent::Usage {
            message: MessageId(RUN.into()),
            model: String::new(),
            turn: totals.clone(),
            totals,
            context_size: None,
            context_window: 0,
            stop_reason: None,
        };
        let view = fold([
            told(call(CALL, ToolStatus::Running)),
            subagent(CALL, None, None),
            (Some(origin(CALL)), billed),
        ]);
        let expected = Task {
            call: id(CALL),
            part: None,
            thread: None,
            name: NAME.into(),
            status: TaskStatus::Working,
            owner: None,
            tool: Some(TOOL.into()),
            parent: None,
            started_at: Some(AT),
            ended_at: None,
            cost: Some(COST),
        };
        assert_eq!(view.tasks(), [expected]);
    }

    #[test_case(vec![], TaskStatus::Idle ; "ahead_of_its_first_prompt")]
    #[test_case(vec![run_began(CALL)], TaskStatus::Working ; "at_a_prompt")]
    #[test_case(vec![run_began(CALL), run_ended(CALL)], TaskStatus::Idle ; "between_prompts")]
    fn a_session_of_a_plugin_rests_between_prompts(
        runs: Vec<(Option<Origin>, SessionEvent)>,
        status: TaskStatus,
    ) {
        let view = fold([subagent(CALL, None, None)].into_iter().chain(runs));
        let tasks = view.tasks();
        assert_eq!(tasks[0].status, status);
        assert_eq!(tasks[0].owner, Some(TaskOwner::Plugin(PLUGIN.into())));
    }

    /// Its session mostly closes first, without a word on how it went.
    #[test_case(None, ToolStatus::Running, TaskStatus::Working ; "at_work")]
    #[test_case(None, ToolStatus::Error, TaskStatus::Error ; "its_call_failed_first")]
    #[test_case(Some(SubagentStatus::Done), ToolStatus::Running, TaskStatus::Done ; "closed_first")]
    #[test_case(Some(SubagentStatus::Done), ToolStatus::Error, TaskStatus::Error ; "closed_and_failed")]
    #[test_case(Some(SubagentStatus::Error), ToolStatus::Done, TaskStatus::Error ; "its_plugin_says_why")]
    #[test_case(Some(SubagentStatus::Cancelled), ToolStatus::Error, TaskStatus::Cancelled ; "stopped")]
    fn the_most_specific_end_of_a_subagent_counts(
        ended: Option<SubagentStatus>,
        of_call: ToolStatus,
        status: TaskStatus,
    ) {
        let view = fold([
            told(call(CALL, ToolStatus::Running)),
            subagent(CALL, None, ended),
            told(call(CALL, of_call)),
        ]);
        assert_eq!(statuses(&view), [(CALL.to_owned(), status)]);
    }

    /// The `task` calls of a moved batch go on when it ends by itself.
    #[test_case(ToolStatus::Done, TaskStatus::Working ; "ended")]
    #[test_case(ToolStatus::Cancelled, TaskStatus::Cancelled ; "stopped")]
    #[test_case(ToolStatus::Lost, TaskStatus::Error ; "lost")]
    fn a_subagent_goes_down_with_the_call_it_runs_under(end: ToolStatus, status: TaskStatus) {
        let view = fold([
            told(moved(CALL, AT)),
            subagent(PIECE, Some(CALL), None),
            run_began(PIECE),
            told(over(end)),
        ]);
        let tasks = view.tasks();
        let piece = tasks.iter().find(|task| task.call == id(PIECE)).unwrap();
        assert_eq!((piece.status, &piece.parent), (status, &Some(id(CALL))));
    }

    #[test]
    fn a_moved_subagent_is_one_task_and_stays_at_work() {
        let view = fold([
            subagent(CALL, None, None),
            run_began(CALL),
            told(moved(CALL, AT)),
            run_ended(CALL),
        ]);
        let tasks = view.tasks();
        assert_eq!(statuses(&view), [(CALL.to_owned(), TaskStatus::Working)]);
        assert_eq!(tasks[0].name, NAME);
        assert_eq!(tasks[0].owner, Some(TaskOwner::Plugin(PLUGIN.into())));
    }

    #[test_case(moved(CALL, AT), TaskStatus::Working ; "while_its_call_runs")]
    #[test_case(over(ToolStatus::Cancelled), TaskStatus::Cancelled ; "as_its_call_ended")]
    fn a_part_ends_by_its_own_word_or_with_its_call(call: ToolCall, left: TaskStatus) {
        let parts = vec![
            part(PART, ToolStatus::Done),
            part(OTHER_PART, ToolStatus::Running),
        ];
        let view = fold([told(ToolCall { parts, ..call })]);
        let expected = [
            (CALL.to_owned(), left),
            (part_task_id(CALL, PART), TaskStatus::Done),
            (part_task_id(CALL, OTHER_PART), left),
        ];
        assert_eq!(statuses(&view), expected);
    }

    #[test_case(&[], false ; "a_call_without_parts")]
    #[test_case(&[ToolStatus::Running, ToolStatus::Done], true ; "one_part_works")]
    #[test_case(&[ToolStatus::Done, ToolStatus::Done], false ; "it_works_on_after_its_parts")]
    fn a_call_is_listed_through_its_parts(parts: &[ToolStatus], expected: bool) {
        let parts = parts.iter().zip([PART, OTHER_PART]);
        let parts = parts.map(|(status, id)| part(id, status.clone())).collect();
        let call = moved(CALL, AT);
        let tasks = fold([told(ToolCall { parts, ..call })]).tasks();
        assert_eq!(tasks[0].is_wrapper(&tasks), expected);
        assert!(!tasks[1..].iter().any(|task| task.is_wrapper(&tasks)));
    }

    /// Two threads of an old session can use one id.
    #[test]
    fn tasks_come_in_the_order_they_moved() {
        let of_child = SessionEvent::ToolCall {
            call: moved(CALL, AT + 2),
        };
        let view = fold([
            told(moved(CALL, AT + 3)),
            told(moved(OTHER_CALL, AT + 1)),
            subagent(PIECE, None, None),
            (Some(origin(PIECE)), of_child),
        ]);
        let tasks = view.tasks().into_iter();
        let listed: Vec<_> = tasks.map(|task| (task.id(), task.thread)).collect();
        let child = Some(origin(PIECE).child);
        let expected = [
            (PIECE.to_owned(), None),
            (OTHER_CALL.to_owned(), None),
            (CALL.to_owned(), child),
            (CALL.to_owned(), None),
        ];
        assert_eq!(listed, expected);
    }

    #[test_case(None, &[] ; "with_all_its_parts")]
    #[test_case(Some(PART), &[CALL, OTHER_PART_ID] ; "one_part")]
    fn a_forgotten_task_is_not_listed(forgotten: Option<&str>, left: &[&str]) {
        let parts = [PART, OTHER_PART].map(|id| part(id, ToolStatus::Done));
        let forgotten = SessionEvent::TaskForgotten {
            call: id(CALL),
            part: forgotten.map(str::to_owned),
        };
        let call = ToolCall {
            parts: parts.into(),
            ..over(ToolStatus::Done)
        };
        let view = fold([told(call), (None, forgotten)]);
        let listed: Vec<String> = view.tasks().iter().map(Task::id).collect();
        assert_eq!(listed, left);
    }
}
