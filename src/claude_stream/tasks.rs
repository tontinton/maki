//! Claude Code's task messages for headless output. Parallel subagents
//! interleave their messages on the wire, and these tell a client which
//! subagent said what, how far it got and how it ended.
//!
//! A client links a message to its subagent by matching `parent_tool_use_id`
//! to the task's `tool_use_id`. The host stamps a nested subagent's events
//! with the top-level subagent above it, so one task here is a top-level
//! subagent together with everything under it.
//!
//! Each task is announced once and ended once, whatever comes after.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use maki_agent::EndReason;
use maki_protocol::{Origin, SessionId, SubagentEnd, SubagentStatus};
use maki_providers::Message;
use serde::Serialize;

/// Claude Code's `task_type` for a subagent.
const SUBAGENT_TASK_TYPE: &str = "local_agent";
/// Claude Code points `output_file` at the task's output. Maki keeps a
/// subagent's transcript in the session, so there is no file to name.
const NO_OUTPUT_FILE: &str = "";

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum TaskMessage {
    Started(TaskStarted),
    Progress(TaskProgress),
    Notification(TaskNotification),
}

impl TaskMessage {
    pub(crate) fn subtype(&self) -> &'static str {
        match self {
            Self::Started(_) => "task_started",
            Self::Progress(_) => "task_progress",
            Self::Notification(_) => "task_notification",
        }
    }
}

/// Claude Code names a task twice. Built from one id, so the two never differ.
#[derive(Serialize)]
struct TaskRef {
    task_id: String,
    tool_use_id: String,
}

impl TaskRef {
    fn new(id: &str) -> Self {
        Self {
            task_id: id.to_owned(),
            tool_use_id: id.to_owned(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct TaskStarted {
    #[serde(flatten)]
    task: TaskRef,
    description: String,
    task_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct TaskProgress {
    #[serde(flatten)]
    task: TaskRef,
    description: String,
    usage: TaskUsage,
    last_tool_name: String,
}

#[derive(Serialize)]
pub(crate) struct TaskNotification {
    #[serde(flatten)]
    task: TaskRef,
    status: TaskStatus,
    output_file: &'static str,
    summary: String,
    usage: TaskUsage,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TaskStatus {
    Completed,
    Failed,
    Stopped,
}

#[derive(Serialize)]
struct TaskUsage {
    total_tokens: u64,
    tool_uses: u32,
    duration_ms: u64,
}

struct Task {
    child: SessionId,
    /// The call that opened the subagent.
    id: String,
    description: String,
    /// Epoch milliseconds.
    started_at: u64,
    /// The last turn's context, which is how Claude Code counts a subagent's
    /// tokens.
    total_tokens: u64,
    tool_uses: u32,
}

impl Task {
    fn usage(&self) -> TaskUsage {
        TaskUsage {
            total_tokens: self.total_tokens,
            tool_uses: self.tool_uses,
            duration_ms: epoch_ms().saturating_sub(self.started_at),
        }
    }

    fn notification(self, status: TaskStatus, summary: String) -> TaskMessage {
        TaskMessage::Notification(TaskNotification {
            task: TaskRef::new(&self.id),
            status,
            output_file: NO_OUTPUT_FILE,
            summary,
            usage: self.usage(),
        })
    }
}

/// A subagent's own fields of a `SessionEvent::Subagent`.
pub(crate) struct Announced<'a> {
    pub(crate) origin: &'a Origin,
    pub(crate) name: &'a str,
    pub(crate) prompt: Option<&'a str>,
    pub(crate) started_at: u64,
    pub(crate) ended: Option<&'a SubagentEnd>,
}

pub(crate) struct SubagentTasks {
    /// In start order, so tasks that end together report in that order.
    running: Vec<Task>,
    ended: HashSet<SessionId>,
    /// How the stream names a tool, so `last_tool_name` matches the tool
    /// calls next to it.
    tool_name: fn(&str) -> &str,
}

impl SubagentTasks {
    pub(crate) fn new(tool_name: fn(&str) -> &str) -> Self {
        Self {
            running: Vec::new(),
            ended: HashSet::new(),
            tool_name,
        }
    }

    /// The host announces a subagent before its first event and again with
    /// its end, so the first announcement starts the task and the end ends it.
    pub(crate) fn announced(&mut self, subagent: Announced<'_>) -> Vec<TaskMessage> {
        let child = &subagent.origin.child;
        if self.ended.contains(child) {
            return Vec::new();
        }
        let mut messages = Vec::new();
        if !self.running.iter().any(|task| task.child == *child) {
            let id = subagent.origin.parent_tool_call.0.clone();
            messages.push(TaskMessage::Started(TaskStarted {
                task: TaskRef::new(&id),
                description: subagent.name.to_owned(),
                task_type: SUBAGENT_TASK_TYPE,
                prompt: subagent.prompt.map(str::to_owned),
            }));
            self.running.push(Task {
                child: child.clone(),
                id,
                description: subagent.name.to_owned(),
                started_at: subagent.started_at,
                total_tokens: 0,
                tool_uses: 0,
            });
        }
        if let Some(end) = subagent.ended {
            let (status, summary) = verdict(end);
            messages.extend(self.end_where(|task| task.child == *child, status, summary));
        }
        messages
    }

    /// A turn of the subagent, which reports progress when it called tools.
    pub(crate) fn turn(
        &mut self,
        child: &SessionId,
        total_tokens: u64,
        message: &Message,
    ) -> Option<TaskMessage> {
        let task = self.running.iter_mut().find(|task| task.child == *child)?;
        task.total_tokens = total_tokens;
        let mut last_tool = None;
        for (_, name, _) in message.tool_uses() {
            task.tool_uses += 1;
            last_tool = Some(name);
        }
        let last_tool = last_tool?;
        Some(TaskMessage::Progress(TaskProgress {
            task: TaskRef::new(&task.id),
            description: task.description.clone(),
            usage: task.usage(),
            last_tool_name: (self.tool_name)(last_tool).to_owned(),
        }))
    }

    /// For when the session ends, so no `task_started` is left without its end.
    pub(crate) fn finish(&mut self) -> Vec<TaskMessage> {
        self.end_where(
            |_| true,
            TaskStatus::Stopped,
            EndReason::Cancelled.to_string(),
        )
    }

    fn end_where(
        &mut self,
        ends: impl Fn(&Task) -> bool,
        status: TaskStatus,
        summary: String,
    ) -> Vec<TaskMessage> {
        let mut messages = Vec::new();
        for task in self.running.extract_if(.., |task| ends(task)) {
            self.ended.insert(task.child.clone());
            messages.push(task.notification(status.clone(), summary.clone()));
        }
        messages
    }
}

/// The host reads a failure after a stop as cancelled, and a close with no
/// report as done.
fn verdict(end: &SubagentEnd) -> (TaskStatus, String) {
    let status = match end.status {
        SubagentStatus::Done => TaskStatus::Completed,
        SubagentStatus::Error => TaskStatus::Failed,
        SubagentStatus::Cancelled | SubagentStatus::Unknown(_) => TaskStatus::Stopped,
    };
    (status, end.summary.clone().unwrap_or_default())
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use maki_protocol::ToolCallId;
    use maki_providers::{ContentBlock, Role};
    use serde_json::{Value, json};
    use test_case::test_case;

    use super::*;

    const TASK_ID: &str = "toolu_task";
    const OTHER_TASK_ID: &str = "toolu_other";
    const CHILD: &str = "child-a";
    const OTHER_CHILD: &str = "child-b";
    const DESCRIPTION: &str = "Find the auth middleware";
    const PROMPT: &str = "find where auth is checked";
    const ANSWER: &str = "auth lives in src/auth.rs";
    const TOOL: &str = "read";
    const WIRE_TOOL: &str = "Read";
    const CONTEXT_TOKENS: u64 = 1_200;
    const STARTED: &str = "task_started";
    const PROGRESS: &str = "task_progress";
    const NOTIFICATION: &str = "task_notification";
    const ONCE: &str = "a task is announced once and ended once";

    fn wire_name(name: &str) -> &str {
        if name == TOOL { WIRE_TOOL } else { name }
    }

    fn origin(task: &str, child: &str) -> Origin {
        Origin {
            parent_tool_call: ToolCallId(task.into()),
            child: SessionId(child.into()),
            depth: 1,
        }
    }

    fn announce<'a>(origin: &'a Origin, ended: Option<&'a SubagentEnd>) -> Announced<'a> {
        Announced {
            origin,
            name: DESCRIPTION,
            prompt: Some(PROMPT),
            started_at: epoch_ms(),
            ended,
        }
    }

    fn end(status: SubagentStatus) -> SubagentEnd {
        SubagentEnd {
            status,
            summary: Some(ANSWER.into()),
            ended_at: None,
        }
    }

    fn tool_turn() -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: String::new(),
                name: TOOL.into(),
                input: Value::Null,
                thought_signature: None,
                input_error: None,
            }],
            ..Default::default()
        }
    }

    fn wire(messages: impl IntoIterator<Item = TaskMessage>) -> Vec<(&'static str, Value)> {
        messages
            .into_iter()
            .map(|message| (message.subtype(), serde_json::to_value(message).unwrap()))
            .collect()
    }

    #[test]
    fn a_subagent_starts_progresses_and_ends() {
        let mut tasks = SubagentTasks::new(wire_name);
        let origin = origin(TASK_ID, CHILD);

        let [(STARTED, started)] = &wire(tasks.announced(announce(&origin, None)))[..] else {
            panic!("the first announcement starts the task");
        };
        assert_eq!(
            *started,
            json!({
                "task_id": TASK_ID,
                "tool_use_id": TASK_ID,
                "description": DESCRIPTION,
                "task_type": SUBAGENT_TASK_TYPE,
                "prompt": PROMPT,
            })
        );
        assert!(
            tasks.announced(announce(&origin, None)).is_empty(),
            "{ONCE}"
        );

        let progress = tasks.turn(&origin.child, CONTEXT_TOKENS, &tool_turn());
        let [(PROGRESS, progress)] = &wire(progress)[..] else {
            panic!("a turn that called tools reports progress");
        };
        assert_eq!(progress["last_tool_name"], WIRE_TOOL);
        assert_eq!(progress["usage"]["tool_uses"], 1);
        assert_eq!(progress["usage"]["total_tokens"], CONTEXT_TOKENS);

        let done = end(SubagentStatus::Done);
        let [(NOTIFICATION, ended)] = &wire(tasks.announced(announce(&origin, Some(&done))))[..]
        else {
            panic!("the announced end ends the task");
        };
        assert_eq!(ended["status"], "completed");
        assert_eq!(ended["summary"], ANSWER);
        assert_eq!(ended["output_file"], NO_OUTPUT_FILE);

        assert!(
            tasks.announced(announce(&origin, Some(&done))).is_empty(),
            "{ONCE}"
        );
        assert!(tasks.finish().is_empty(), "{ONCE}");
    }

    #[test]
    fn the_session_end_stops_every_open_task() {
        let mut tasks = SubagentTasks::new(wire_name);
        let first = origin(TASK_ID, CHILD);
        let second = origin(OTHER_TASK_ID, OTHER_CHILD);
        tasks.announced(announce(&first, None));
        tasks.announced(announce(&second, None));

        let ended = wire(tasks.finish());

        let ids: Vec<&Value> = ended.iter().map(|(_, task)| &task["task_id"]).collect();
        assert_eq!(ids, [TASK_ID, OTHER_TASK_ID]);
        assert!(ended.iter().all(|(_, task)| task["status"] == "stopped"));
    }

    #[test_case(SubagentStatus::Done, TaskStatus::Completed ; "done")]
    #[test_case(SubagentStatus::Error, TaskStatus::Failed ; "error")]
    #[test_case(SubagentStatus::Cancelled, TaskStatus::Stopped ; "cancelled")]
    fn verdict_follows_the_hosts_status(status: SubagentStatus, expected: TaskStatus) {
        assert_eq!(verdict(&end(status)).0, expected);
    }
}
