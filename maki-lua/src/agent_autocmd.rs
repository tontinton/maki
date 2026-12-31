//! Every event the host fires, and the one place that classifies its fields.
//! Agent events are turned into host events here too, for the session host
//! under every frontend, so a plugin sees the same events whichever way maki
//! was started.
//! Turn events follow the origin each run opens with, never its `Done`
//! reason: a compaction run is no turn, cancelled or not.

use std::fmt::Display;

use maki_agent::{AgentEvent, DoneReason, Envelope, RunOrigin};
use maki_providers::{Message, TokenUsage};
use serde::Serialize;
use serde_json::Value;
use strum::{EnumDiscriminants, EnumString, IntoStaticStr, VariantArray};

use crate::EventHandle;

const SESSION_ID: &str = "session_id";

/// Where a `TurnComplete` reply lands, in the payload and in
/// [`HostEventKind::fields`] alike.
pub(crate) const MESSAGE_KEY: &str = "message";

/// Every event the host fires, one variant each, and [`EventHandle::fire`]
/// takes nothing else. Each field lands in the payload, so
/// `every_payload_key_is_classified_once` sees a new field before any plugin
/// does.
#[derive(Debug, Serialize, IntoStaticStr, EnumDiscriminants)]
#[serde(untagged)]
#[strum_discriminants(name(HostEventKind), derive(VariantArray, IntoStaticStr, EnumString))]
pub enum HostEvent<'a> {
    TurnStart {
        text: &'a str,
    },
    ToolStart {
        tool_id: &'a str,
        tool: &'a str,
    },
    ToolDone {
        tool_id: &'a str,
        tool: &'a str,
        is_error: bool,
        bytes: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    TurnComplete {
        /// Beside the payload JSON, which would drop its nulls and inline
        /// base64 for every image. The Lua thread builds the table plugins know.
        #[serde(skip)]
        message: &'a Message,
        usage: &'a TokenUsage,
        duration_ms: u64,
        /// Absent when nothing was streamed.
        #[serde(skip_serializing_if = "Option::is_none")]
        ttft_ms: Option<u64>,
        /// Absent when the host does not know the gauge.
        #[serde(skip_serializing_if = "Option::is_none")]
        context_size: Option<u32>,
        context_window: u32,
        /// The task id of the subagent that ran the turn, so a listener can
        /// tell whose context it is watching. Absent for the main session.
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
    },
    AutoCompacting {
        context_size: u32,
        context_window: u32,
    },
    CompactionDone {
        context_size_before: u32,
        context_size_after: u32,
        context_window: u32,
        summary: &'a str,
        /// The plugin whose `agent.compact` layer wrote the result, absent
        /// for maki's own.
        #[serde(skip_serializing_if = "Option::is_none")]
        plugin: Option<&'a str>,
    },
    TurnEnd {
        reason: &'static str,
        usage: &'a TokenUsage,
        cost: Option<f64>,
        list_cost: Option<f64>,
        context_size: u32,
        context_window: u32,
        num_turns: u32,
    },
    TurnError {
        message: &'a str,
    },
    PlanReady {
        path: &'a str,
    },
    SessionReset {},
    SessionRewound {},
    SessionEnd {
        reason: &'a str,
        deadline_ms: Option<u64>,
    },
    SessionFocusChanged {
        #[serde(skip_serializing_if = "Option::is_none")]
        previous_session_id: Option<String>,
    },
    SessionStatusChanged {
        title: &'a str,
        status: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        attention: Option<String>,
        focused: bool,
    },
    SessionTitleChanged {
        title: &'a str,
        focused: bool,
    },
    SessionCwdChanged {
        cwd: &'a str,
    },
    TaskStatusChanged {
        id: &'a str,
        name: &'a str,
        status: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        plugin: Option<&'a str>,
    },
    TaskStopped {
        id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        plugin: Option<&'a str>,
    },
    TaskFocusChanged {
        id: &'a str,
    },
    JobStart {
        id: u32,
        plugin: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<&'a str>,
        command: &'a str,
        shared: bool,
    },
    JobExit {
        id: u32,
        plugin: &'a str,
        exit_code: i32,
        shared: bool,
    },
    ModelChanged {
        model: Value,
        previous_spec: String,
    },
    InputChanged {
        text: &'a str,
        cursor: usize,
        anchor: Option<usize>,
        version: u64,
        source: Option<&'a str>,
        cursor_only: bool,
    },
    /// Not about a session: the mode is global.
    ModeChanged {
        old_mode: &'static str,
        new_mode: &'static str,
    },
    FileIndexReady {
        root: Option<&'a str>,
        files: usize,
        crashed: bool,
        truncated: bool,
    },
    /// An ask waits and no attached client answers it.
    AskPending {
        id: &'a str,
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<&'a str>,
    },
}

impl HostEvent<'_> {
    pub fn name(&self) -> &'static str {
        self.into()
    }

    /// The `ev.data` subscribers get. {session_id} is the session the event
    /// is about, absent only for one that is about no session.
    pub fn payload(&self, session_id: Option<&dyn Display>) -> Value {
        let mut data = serde_json::to_value(self).unwrap_or_else(|e| {
            tracing::warn!(event = self.name(), error = %e, "host event payload did not serialize");
            Value::Null
        });
        if let (Some(id), Some(map)) = (session_id, data.as_object_mut()) {
            map.insert(SESSION_ID.into(), Value::String(id.to_string()));
        }
        data
    }

    /// The reply the Lua thread sets under [`MESSAGE_KEY`]. No other event
    /// carries one.
    pub(crate) fn lua_message(&self) -> Option<&Message> {
        match self {
            Self::TurnComplete { message, .. } => Some(message),
            _ => None,
        }
    }
}

/// The keys of one host event's payload, sorted by whether they are
/// conversation content. A subscriber without `session_read` gets only the
/// metadata, so a key nobody sorted is left out rather than leaked.
pub struct EventFields {
    pub content: &'static [&'static str],
    pub metadata: &'static [&'static str],
}

impl EventFields {
    /// [`HostEvent::payload`] adds `session_id` to every event about a
    /// session, so no row has to list it.
    pub fn is_metadata(&self, key: &str) -> bool {
        key == SESSION_ID || self.metadata.contains(&key)
    }
}

impl HostEventKind {
    pub fn fields(self) -> EventFields {
        let (content, metadata): (&'static [&'static str], &'static [&'static str]) = match self {
            Self::TurnStart => (&["text"], &[]),
            Self::ToolStart => (&[], &["tool_id", "tool"]),
            Self::ToolDone => (
                &["input"],
                &["tool_id", "tool", "is_error", "bytes", "duration_ms"],
            ),
            Self::AutoCompacting => (&[], &["context_size", "context_window"]),
            Self::TurnComplete => (
                &[MESSAGE_KEY],
                &[
                    "usage",
                    "duration_ms",
                    "ttft_ms",
                    "context_size",
                    "context_window",
                    "id",
                ],
            ),
            Self::CompactionDone => (
                &["summary"],
                &[
                    "context_size_before",
                    "context_size_after",
                    "context_window",
                    "plugin",
                ],
            ),
            Self::TurnEnd => (
                &[],
                &[
                    "reason",
                    "usage",
                    "cost",
                    "list_cost",
                    "context_size",
                    "context_window",
                    "num_turns",
                ],
            ),
            Self::TurnError => (&[], &["message"]),
            Self::PlanReady => (&[], &["path"]),
            Self::SessionReset | Self::SessionRewound => (&[], &[]),
            Self::SessionEnd => (&[], &["reason", "deadline_ms"]),
            Self::SessionFocusChanged => (&[], &["previous_session_id"]),
            Self::SessionStatusChanged => (&[], &["title", "status", "attention", "focused"]),
            Self::SessionTitleChanged => (&[], &["title", "focused"]),
            Self::SessionCwdChanged => (&[], &["cwd"]),
            Self::TaskStatusChanged => (&[], &["id", "name", "status", "plugin"]),
            Self::TaskStopped => (&[], &["id", "plugin"]),
            Self::TaskFocusChanged => (&[], &["id"]),
            Self::JobStart => (&["command"], &["id", "plugin", "name", "shared"]),
            Self::JobExit => (&[], &["id", "plugin", "exit_code", "shared"]),
            Self::ModelChanged => (&[], &["model", "previous_spec"]),
            Self::InputChanged => (
                &["text"],
                &["cursor", "anchor", "version", "source", "cursor_only"],
            ),
            Self::ModeChanged => (&[], &["old_mode", "new_mode"]),
            Self::FileIndexReady => (&[], &["root", "files", "crashed", "truncated"]),
            Self::AskPending => (&[], &["id", "kind", "tool", "title"]),
        };
        EventFields { content, metadata }
    }
}

/// `None` for a name the host never fires, which is a plugin's own event and
/// nobody else's to classify.
pub fn host_event_fields(event: &str) -> Option<EventFields> {
    event.parse().ok().map(HostEventKind::fields)
}

/// `origin` is what [`maki_agent::RunTracker::observe`] said of `envelope`.
pub fn dispatch(
    handle: &EventHandle,
    session_id: &dyn Display,
    envelope: &Envelope,
    origin: Option<&RunOrigin>,
) {
    let task_id = envelope
        .subagent
        .as_ref()
        .map(|s| s.parent_tool_use_id.as_str());
    if let Some(event) = host_event_for(&envelope.event, task_id, origin) {
        handle.fire(Some(session_id), event);
    }
}

/// Subagent envelopes carry the parent's `session_id`, so firing on them too
/// would double count every budget and every tool the parent already reported,
/// and a subagent compacting would look like the main context shrank. The one
/// exception is `TurnComplete`: it carries the subagent's own gauge, so
/// context can be watched mid-turn, and `data.id` says whose context it is
/// (absent for the main session's own turns).
///
/// This runs on every envelope, streaming deltas included, and almost all of
/// them map to nothing, so the event borrows and only a mapped one pays for
/// a payload.
pub fn host_event_for<'a>(
    event: &'a AgentEvent,
    task_id: Option<&'a str>,
    origin: Option<&RunOrigin>,
) -> Option<HostEvent<'a>> {
    if task_id.is_some() && !matches!(event, AgentEvent::TurnComplete(_)) {
        return None;
    }
    let in_turn = origin.is_some_and(RunOrigin::is_turn);
    match event {
        AgentEvent::RunStarted {
            origin: RunOrigin::Prompt { text, .. } | RunOrigin::Woken { text, .. },
        } => Some(HostEvent::TurnStart { text }),
        AgentEvent::ToolStart(e) => Some(HostEvent::ToolStart {
            tool_id: &e.id,
            tool: &e.tool,
        }),
        AgentEvent::ToolDone(e) => Some(HostEvent::ToolDone {
            tool_id: &e.id,
            tool: &e.tool,
            is_error: e.is_error,
            bytes: e.output.as_text().len(),
            input: e.call.as_ref().map(|call| &call.input),
            duration_ms: e.call.as_ref().map(|call| call.duration.as_millis() as u64),
        }),
        AgentEvent::TurnComplete(e) => Some(HostEvent::TurnComplete {
            message: &e.message,
            usage: &e.usage,
            duration_ms: e.duration_ms,
            ttft_ms: e.ttft_ms,
            context_size: e.context_size,
            context_window: e.context_window,
            id: task_id,
        }),
        AgentEvent::AutoCompacting {
            context_size,
            context_window,
        } => Some(HostEvent::AutoCompacting {
            context_size: *context_size,
            context_window: *context_window,
        }),
        AgentEvent::CompactionDone {
            context_size_before,
            context_size_after,
            context_window,
            summary,
            plugin,
            ..
        } => Some(HostEvent::CompactionDone {
            context_size_before: *context_size_before,
            context_size_after: *context_size_after,
            context_window: *context_window,
            summary,
            plugin: plugin.as_deref(),
        }),
        AgentEvent::HistoryCut { .. } => Some(HostEvent::SessionRewound {}),
        AgentEvent::Done {
            reason,
            usage,
            cost,
            list_cost,
            context_size,
            context_window,
            num_turns,
        } if in_turn => {
            debug_assert_ne!(*reason, DoneReason::Compact, "a turn ended as a compaction");
            Some(HostEvent::TurnEnd {
                reason: turn_end_reason(*reason)?,
                usage,
                cost: *cost,
                list_cost: *list_cost,
                context_size: *context_size,
                context_window: *context_window,
                num_turns: *num_turns,
            })
        }
        AgentEvent::Error { message, .. } if in_turn => Some(HostEvent::TurnError { message }),
        _ => None,
    }
}

/// `None` for `Compact`: only a compaction run ends that way, and that run
/// is no turn.
fn turn_end_reason(reason: DoneReason) -> Option<&'static str> {
    Some(match reason {
        DoneReason::EndTurn => "finished",
        DoneReason::MaxTokens => "max_tokens",
        DoneReason::MaxTurns => "max_turns",
        DoneReason::MaxBudget => "max_budget",
        DoneReason::Cancelled => "cancelled",
        DoneReason::Dropped => "dropped",
        DoneReason::Compact => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, LazyLock};
    use std::time::Duration;

    use maki_agent::tools::ToolRegistry;
    use maki_agent::{
        CallRecord, RunTotals, SessionMailbox, ToolDoneEvent, ToolOutput, ToolStartEvent,
        TurnCompleteEvent,
    };
    use maki_providers::{ContentBlock, Message, Role};
    use maki_storage::id::MakiId;
    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::PluginHost;
    use crate::test_support::runtime;

    const SESSION: &str = "session-x";
    const TOOL_TEXT: &str = "ok";
    const TOOL_COMMAND: &str = "cargo test";
    const TOOL_MILLIS: u64 = 42;
    const PROMPT_INPUT: u64 = 1;
    const OUTPUT_TOKENS: u64 = 200;
    const RESPONSE_MS: u64 = 2_000;
    const TTFT_MS: u64 = 500;

    fn prompted() -> RunOrigin {
        RunOrigin::Prompt {
            input: PROMPT_INPUT,
            text: SAMPLE_TEXT.into(),
        }
    }

    /// What `event` fires inside a prompted run.
    fn fired(event: &AgentEvent) -> Option<(&'static str, Value)> {
        host_event_for(event, None, Some(&prompted()))
            .map(|e| (e.name(), e.payload(Some(&SESSION))))
    }

    fn done(reason: DoneReason) -> AgentEvent {
        AgentEvent::Done {
            usage: TokenUsage {
                input: 1_000,
                output: 500,
                ..Default::default()
            },
            cost: Some(0.05),
            list_cost: Some(0.25),
            context_size: 12_000,
            context_window: 200_000,
            num_turns: 4,
            reason,
        }
    }

    fn turn_complete(message: Message, context_size: Option<u32>) -> AgentEvent {
        AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message,
            usage: TokenUsage::default(),
            model: "m".into(),
            provider: Default::default(),
            cost: None,
            subsidised_list_cost: None,
            context_size,
            context_window: 200_000,
            stop_reason: None,
            duration_ms: RESPONSE_MS,
            ttft_ms: None,
        }))
    }

    fn tool_done() -> AgentEvent {
        AgentEvent::ToolDone(Box::new(ToolDoneEvent {
            id: "t1".into(),
            tool: "bash".into(),
            output: Arc::new(ToolOutput::Plain(TOOL_TEXT.into())),
            is_error: false,
            annotation: None,
            written_path: None,
            call: Some(Box::new(CallRecord {
                input: json!({ "command": TOOL_COMMAND }),
                duration: Duration::from_millis(TOOL_MILLIS),
            })),
            backgrounded: false,
        }))
    }

    #[test]
    fn tool_done_carries_the_call() {
        let (_, data) = fired(&tool_done()).unwrap();
        assert_eq!(data["input"]["command"], TOOL_COMMAND);
        assert_eq!(data["duration_ms"], TOOL_MILLIS);
        assert_eq!(data["bytes"], TOOL_TEXT.len());
        assert_eq!(data["is_error"], false);
    }

    fn error() -> AgentEvent {
        AgentEvent::Error {
            message: "boom".into(),
            auth: false,
            totals: RunTotals::default(),
        }
    }

    fn every_event() -> Vec<AgentEvent> {
        vec![
            AgentEvent::RunStarted { origin: prompted() },
            AgentEvent::ToolStart(Box::new(ToolStartEvent {
                id: "t1".into(),
                tool: "bash".into(),
                summary: String::new(),
                render_header: None,
                annotation: None,
                input: None,
                raw_input: None,
                compact_header: None,
            })),
            tool_done(),
            turn_complete(no_reply(), Some(150_000)),
            AgentEvent::AutoCompacting {
                context_size: 1,
                context_window: 2,
            },
            AgentEvent::CompactionDone {
                context_size_before: 100_000,
                context_size_after: 30_000,
                context_window: 200_000,
                summary: String::new(),
                duration_ms: 0,
                plugin: None,
            },
            AgentEvent::HistoryCut {
                keep_through: None,
                context_size: 0,
            },
            done(DoneReason::EndTurn),
            error(),
        ]
    }

    #[test_case(DoneReason::EndTurn, Some("finished") ; "finished")]
    #[test_case(DoneReason::MaxTokens, Some("max_tokens") ; "max_tokens")]
    #[test_case(DoneReason::MaxTurns, Some("max_turns") ; "max_turns")]
    #[test_case(DoneReason::MaxBudget, Some("max_budget") ; "max_budget")]
    #[test_case(DoneReason::Cancelled, Some("cancelled") ; "cancelled")]
    #[test_case(DoneReason::Dropped, Some("dropped") ; "dropped")]
    fn done_maps_to_a_turn_end_reason(reason: DoneReason, expected: Option<&str>) {
        let fired = fired(&done(reason));
        let got = fired
            .as_ref()
            .map(|(event, data)| (*event, data["reason"].as_str().unwrap_or_default()));
        assert_eq!(got, expected.map(|reason| ("TurnEnd", reason)));
    }

    /// A goal loop hearing `TurnEnd` after a compaction would inject
    /// "continue" mid cleanup, so only a turn's run fires turn events, and
    /// whatever reason it ends with. Only a compaction run ends `Compact`.
    #[test_case(Some(prompted()), true ; "prompt")]
    #[test_case(Some(RunOrigin::Woken { input: None, text: String::new() }), true ; "woken")]
    #[test_case(Some(RunOrigin::Compact { input: PROMPT_INPUT }), false ; "manual_compact")]
    #[test_case(Some(RunOrigin::Requested { input: None }), false ; "requested_compact")]
    #[test_case(None, false ; "unannounced_run")]
    fn turn_events_follow_the_origin(origin: Option<RunOrigin>, turn: bool) {
        let fired_by = |event: &AgentEvent| {
            host_event_for(event, None, origin.as_ref()).map(|fired| fired.name())
        };
        let endings = DoneReason::VARIANTS
            .iter()
            .filter(|&&reason| !turn || reason != DoneReason::Compact);
        for event in endings.copied().map(done) {
            assert_eq!(fired_by(&event), turn.then_some("TurnEnd"), "{event:?}");
        }
        assert_eq!(fired_by(&error()), turn.then_some("TurnError"));
        if let Some(origin) = origin.clone() {
            let started = AgentEvent::RunStarted { origin };
            assert_eq!(fired_by(&started), turn.then_some("TurnStart"));
        }
    }

    /// A budget watchdog reads the whole bill off this one payload, so the keys
    /// it charges against have to survive refactors.
    #[test]
    fn turn_end_carries_the_turn_totals() {
        let (_, data) = fired(&done(DoneReason::EndTurn)).unwrap();
        assert_eq!(data["usage"]["input_tokens"], 1_000);
        assert_eq!(data["cost"], 0.05);
        assert_eq!(data["list_cost"], 0.25);
        assert_eq!(data["context_size"], 12_000);
        assert_eq!(data["context_window"], 200_000);
        assert_eq!(data["num_turns"], 4);
    }

    #[test]
    fn every_fired_event_names_its_session() {
        for event in every_event() {
            let (name, data) = fired(&event).unwrap_or_else(|| panic!("{event:?} fires nothing"));
            assert_eq!(data[SESSION_ID], SESSION, "{name}");
        }
    }

    const SAMPLE_TEXT: &str = "some text";

    /// A message the model could actually return, so a fixture never pins a
    /// payload the agent cannot produce.
    fn no_reply() -> Message {
        Message {
            role: Role::Assistant,
            ..Default::default()
        }
    }

    static SAMPLE_MESSAGE: LazyLock<Message> = LazyLock::new(|| Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: SAMPLE_TEXT.into(),
        }],
        ..Default::default()
    });

    /// One of each event with every optional field set, so the payload shows
    /// every key the event can carry. The match is exhaustive, so a new event
    /// does not compile until it is sampled here.
    fn sample(kind: HostEventKind) -> HostEvent<'static> {
        static INPUT: Value = Value::Null;
        match kind {
            HostEventKind::TurnStart => HostEvent::TurnStart { text: SAMPLE_TEXT },
            HostEventKind::ToolStart => HostEvent::ToolStart {
                tool_id: SAMPLE_TEXT,
                tool: SAMPLE_TEXT,
            },
            HostEventKind::ToolDone => HostEvent::ToolDone {
                tool_id: SAMPLE_TEXT,
                tool: SAMPLE_TEXT,
                is_error: false,
                bytes: 0,
                input: Some(&INPUT),
                duration_ms: Some(0),
            },
            HostEventKind::AutoCompacting => HostEvent::AutoCompacting {
                context_size: 0,
                context_window: 0,
            },
            HostEventKind::TurnComplete => HostEvent::TurnComplete {
                message: &SAMPLE_MESSAGE,
                usage: Box::leak(Box::default()),
                duration_ms: 0,
                ttft_ms: Some(0),
                context_size: Some(0),
                context_window: 0,
                id: Some(SAMPLE_TEXT),
            },
            HostEventKind::CompactionDone => HostEvent::CompactionDone {
                context_size_before: 0,
                context_size_after: 0,
                context_window: 0,
                summary: SAMPLE_TEXT,
                plugin: Some(SAMPLE_TEXT),
            },
            HostEventKind::TurnEnd => HostEvent::TurnEnd {
                reason: SAMPLE_TEXT,
                usage: Box::leak(Box::default()),
                cost: Some(0.0),
                list_cost: Some(0.0),
                context_size: 0,
                context_window: 0,
                num_turns: 0,
            },
            HostEventKind::TurnError => HostEvent::TurnError {
                message: SAMPLE_TEXT,
            },
            HostEventKind::PlanReady => HostEvent::PlanReady { path: SAMPLE_TEXT },
            HostEventKind::SessionReset => HostEvent::SessionReset {},
            HostEventKind::SessionRewound => HostEvent::SessionRewound {},
            HostEventKind::SessionEnd => HostEvent::SessionEnd {
                reason: SAMPLE_TEXT,
                deadline_ms: Some(0),
            },
            HostEventKind::SessionFocusChanged => HostEvent::SessionFocusChanged {
                previous_session_id: Some(SAMPLE_TEXT.into()),
            },
            HostEventKind::SessionStatusChanged => HostEvent::SessionStatusChanged {
                title: SAMPLE_TEXT,
                status: SAMPLE_TEXT,
                attention: Some(SAMPLE_TEXT.into()),
                focused: true,
            },
            HostEventKind::SessionTitleChanged => HostEvent::SessionTitleChanged {
                title: SAMPLE_TEXT,
                focused: true,
            },
            HostEventKind::SessionCwdChanged => HostEvent::SessionCwdChanged { cwd: SAMPLE_TEXT },
            HostEventKind::TaskStatusChanged => HostEvent::TaskStatusChanged {
                id: SAMPLE_TEXT,
                name: SAMPLE_TEXT,
                status: SAMPLE_TEXT,
                plugin: Some(SAMPLE_TEXT),
            },
            HostEventKind::TaskStopped => HostEvent::TaskStopped {
                id: SAMPLE_TEXT,
                plugin: Some(SAMPLE_TEXT),
            },
            HostEventKind::TaskFocusChanged => HostEvent::TaskFocusChanged { id: SAMPLE_TEXT },
            HostEventKind::JobStart => HostEvent::JobStart {
                id: 0,
                plugin: SAMPLE_TEXT,
                name: Some(SAMPLE_TEXT),
                command: SAMPLE_TEXT,
                shared: true,
            },
            HostEventKind::JobExit => HostEvent::JobExit {
                id: 0,
                plugin: SAMPLE_TEXT,
                exit_code: 0,
                shared: true,
            },
            HostEventKind::ModelChanged => HostEvent::ModelChanged {
                model: json!({}),
                previous_spec: SAMPLE_TEXT.into(),
            },
            HostEventKind::InputChanged => HostEvent::InputChanged {
                text: SAMPLE_TEXT,
                cursor: 0,
                anchor: Some(0),
                version: 0,
                source: Some(SAMPLE_TEXT),
                cursor_only: false,
            },
            HostEventKind::ModeChanged => HostEvent::ModeChanged {
                old_mode: SAMPLE_TEXT,
                new_mode: SAMPLE_TEXT,
            },
            HostEventKind::FileIndexReady => HostEvent::FileIndexReady {
                root: Some(SAMPLE_TEXT),
                files: 0,
                crashed: false,
                truncated: false,
            },
            HostEventKind::AskPending => HostEvent::AskPending {
                id: SAMPLE_TEXT,
                kind: SAMPLE_TEXT,
                tool: Some(SAMPLE_TEXT),
                title: Some(SAMPLE_TEXT),
            },
        }
    }

    /// A field nobody sorted never reaches a plugin without `session_read`,
    /// which for a metadata field is a silent bug, and a field sorted both
    /// ways leaks its content. Agent and UI events alike go through here.
    #[test]
    fn every_payload_key_is_classified_once() {
        for &kind in HostEventKind::VARIANTS {
            let event = sample(kind);
            let name = event.name();
            let fields = host_event_fields(name).expect("a host event finds its own fields");
            for key in fields.content {
                assert!(!fields.is_metadata(key), "{name}.{key} is both");
            }
            let data = event.payload(Some(&SESSION));
            for key in data.as_object().expect("payloads are objects").keys() {
                assert!(
                    fields.content.contains(&key.as_str()) || fields.is_metadata(key),
                    "{name}.{key} is neither content nor metadata"
                );
            }
        }
    }

    #[test]
    fn turn_complete_exposes_usage_and_timing() {
        let event = AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message: no_reply(),
            usage: TokenUsage {
                output: OUTPUT_TOKENS,
                ..Default::default()
            },
            model: "m".into(),
            provider: Default::default(),
            cost: None,
            subsidised_list_cost: None,
            context_size: None,
            context_window: 200_000,
            stop_reason: None,
            duration_ms: RESPONSE_MS,
            ttft_ms: Some(TTFT_MS),
        }));
        let (name, data) = fired(&event).expect("TurnComplete fires");
        assert_eq!(name, "TurnComplete");
        assert_eq!(data["usage"]["output_tokens"], OUTPUT_TOKENS);
        assert_eq!(data["duration_ms"], RESPONSE_MS);
        assert_eq!(data["ttft_ms"], TTFT_MS);
    }

    #[test]
    fn turn_complete_omits_ttft_when_nothing_was_streamed() {
        let data = fired(&turn_complete(no_reply(), None))
            .expect("TurnComplete fires")
            .1;
        assert_eq!(data["duration_ms"], RESPONSE_MS);
        assert!(data.get("ttft_ms").is_none(), "absent, not zero");
    }

    #[test]
    fn turn_complete_carries_the_run_gauge() {
        let data = fired(&turn_complete(no_reply(), Some(150_000)))
            .expect("TurnComplete fires")
            .1;
        assert_eq!(data["context_size"], 150_000);
        assert_eq!(data["context_window"], 200_000);
        assert!(
            data.get("id").is_none(),
            "the main session has no task to answer"
        );
    }

    /// The reply is not JSON: only the Lua thread can build the table a
    /// plugin expects, so it travels beside the payload.
    #[test]
    fn turn_complete_sends_its_reply_beside_the_payload() {
        let event = turn_complete(SAMPLE_MESSAGE.clone(), Some(150_000));
        let fired = host_event_for(&event, None, None).expect("TurnComplete fires");
        assert_eq!(fired.lua_message(), Some(&*SAMPLE_MESSAGE));
        assert!(
            fired.payload(Some(&SESSION)).get(MESSAGE_KEY).is_none(),
            "a serialized reply would drop nulls and inline base64"
        );
    }

    #[test]
    fn turn_complete_omits_an_unknown_gauge() {
        let data = fired(&turn_complete(no_reply(), None))
            .expect("TurnComplete fires")
            .1;
        assert!(
            data.get("context_size").is_none(),
            "an unknown gauge is absent, not zero"
        );
    }

    #[test]
    fn subagent_envelopes_fire_only_turn_complete() {
        for event in every_event() {
            assert_eq!(
                host_event_for(&event, Some("toolu_sub"), Some(&prompted())).is_some(),
                matches!(event, AgentEvent::TurnComplete(_)),
                "{event:?} leaked from a subagent"
            );
        }
    }

    #[test]
    fn subagent_turn_complete_carries_its_reply() {
        let event = turn_complete(SAMPLE_MESSAGE.clone(), Some(150_000));
        let fired = host_event_for(&event, Some("toolu_sub"), None).expect("TurnComplete fires");
        assert_eq!(fired.payload(Some(&SESSION))["id"], "toolu_sub");
        assert_eq!(fired.lua_message(), Some(&*SAMPLE_MESSAGE));
    }

    const COMPACTS_ON_TURN_END: &str = r#"
        maki.api.create_autocmd("TurnEnd", { callback = function(ev)
            maki.session.request_compact({ session = ev.data.session_id })
        end })
    "#;
    const REQUEST_MISSED: &str = "the request a TurnEnd handler made must be queued by now";

    /// A headless host ends its input after this, so a request from the
    /// last `TurnEnd` never races the session's end.
    #[test]
    fn dispatched_returns_once_the_handlers_ran() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
        host.load_source("compacts_on_turn_end", COMPACTS_ON_TURN_END)
            .unwrap();
        let handle = host.event_handle();
        let ended = Envelope {
            event: done(DoneReason::EndTurn),
            subagent: None,
            run_id: 0,
        };

        dispatch(&handle, &id, &ended, Some(&prompted()));
        runtime().block_on(handle.dispatched());

        assert!(mailbox.take_compact().is_some(), "{REQUEST_MISSED}");
    }
}
