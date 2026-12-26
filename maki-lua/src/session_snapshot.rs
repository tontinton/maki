//! The one shape `maki.session.read()` returns. The UI and the headless
//! drivers all serialize this struct, so a plugin sees the same keys wherever
//! it runs and a new field is one edit instead of three `json!` blobs.

use std::sync::{Arc, Mutex, MutexGuard};

use maki_agent::agent::live_header;
use maki_agent::session::{SessionHeader, StoredSession};
use maki_agent::{AgentEvent, Envelope};
use maki_providers::{TokenUsage, add_cost};
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::StoredMode;
use serde::Serialize;

use crate::EventHandle;

pub const MODE_BUILD: &str = "build";
pub const MODE_PLAN: &str = "plan";
pub const STATUS_IDLE: &str = "idle";
pub const STATUS_WORKING: &str = "working";
pub const STATUS_NEEDS_INPUT: &str = "needs_input";
/// A session no runtime here has open, read from disk.
pub const STATUS_STORED: &str = "stored";

#[derive(Serialize)]
pub struct SessionSnapshot {
    pub id: String,
    /// Working directory the session runs against.
    pub cwd: String,
    /// Left out when the host has no title to give. Never filled with the
    /// session id, so a plugin can tell "no title" from a real one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Model spec as shown in the status bar (`provider/id`).
    pub model: String,
    /// [`MODE_BUILD`] or [`MODE_PLAN`].
    pub mode: &'static str,
    /// Spelled like the thinking setting. Left out by hosts that do not
    /// track it (the headless drivers).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    /// [`STATUS_IDLE`], [`STATUS_WORKING`], [`STATUS_NEEDS_INPUT`], or
    /// [`STATUS_STORED`].
    pub status: &'static str,
    /// Whether this is the session the user is looking at. Always true
    /// for the single-session headless drivers.
    pub focused: bool,
    /// Unix seconds.
    pub updated_at: u64,
    /// Omitted by hosts that hold no queue of their own. An sdk client can
    /// pipeline messages that wait outside the driver's sight, so leaving
    /// this out beats reporting a zero the plugin would trust.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<SessionQueueSnapshot>,
    /// Subagent turns included, their tokens are real spend on this session
    /// too.
    pub usage: TokenUsage,
    /// Main session only. A subagent fills its own window, not ours.
    pub context_size: u32,
    /// Left out for a stored session: the window belongs to a model that is
    /// only resolved when the session opens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// What the session bills, `None` on an unpriced model. No list price
    /// twin here, because `cost` is re-settled from stored usage when a
    /// session resumes and list price is not stored. Per turn list price
    /// lives on the `TurnEnd` autocmd instead.
    pub cost: Option<f64>,
}

impl SessionSnapshot {
    /// What the file says. Nothing runs it here, so no cost: that is settled
    /// against the model's rates when the session opens.
    pub fn stored(session: &StoredSession) -> Self {
        Self::unhosted(session.id, SessionHeader::of(session), STATUS_STORED)
    }

    /// A session a headless driver runs, answered from what it publishes
    /// rather than from a file it may not have written yet.
    pub fn live_headless(id: MakiId, header: SessionHeader) -> Self {
        let status = if header.working {
            STATUS_WORKING
        } else {
            STATUS_IDLE
        };
        Self::unhosted(id, header, status)
    }

    /// A session this host holds no runtime for: no window, cost or queue.
    fn unhosted(id: MakiId, header: SessionHeader, status: &'static str) -> Self {
        Self {
            id: id.to_string(),
            cwd: header.cwd,
            title: Some(header.title),
            model: header.model,
            mode: match header.mode {
                Some(StoredMode::Plan) => MODE_PLAN,
                _ => MODE_BUILD,
            },
            thinking: header.thinking.map(|thinking| thinking.to_string()),
            fast: Some(header.fast),
            status,
            focused: false,
            updated_at: header.updated_at,
            queue: None,
            usage: header.usage,
            context_size: header.context_size,
            context_window: None,
            cost: None,
        }
    }
}

#[derive(Serialize)]
pub struct SessionQueueSnapshot {
    /// Pending user text only. A queued `/compact` is housekeeping, not human
    /// input a supervisor should yield to.
    pub count: usize,
}

/// What a headless host knows about a session before it runs.
pub struct HeadlessMeta {
    pub id: SessionRef,
    pub cwd: String,
    /// Model spec (`provider/id`).
    pub model: String,
    /// Whether an id-less read from outside the session's tool calls and
    /// event handlers means it: only for a host that runs this one session.
    pub focused: bool,
}

#[derive(Default)]
struct Totals {
    usage: TokenUsage,
    cost: Option<f64>,
    context_size: u32,
    context_window: u32,
    working: bool,
}

/// A poisoned lock only means some other run panicked mid-update. The
/// numbers are still whole, so read them instead of losing the session's
/// whole accounting over it.
fn lock(totals: &Mutex<Totals>) -> MutexGuard<'_, Totals> {
    totals.lock().unwrap_or_else(|e| e.into_inner())
}

/// Backs `maki.session.read` for one session a headless host runs: the one of
/// `maki -p` or sdk mode, or each of the sessions ACP runs. The host writes
/// while the Lua thread reads, hence the lock, though the two rarely meet.
#[derive(Clone, Default)]
pub struct HeadlessSnapshot(Arc<Mutex<Totals>>);

impl HeadlessSnapshot {
    /// Fold one envelope in. The drivers already loop over the stream, so
    /// they hand every envelope here and keep no bookkeeping of their own.
    pub fn observe(&self, envelope: &Envelope) {
        let event = &envelope.event;
        let mut totals = lock(&self.0);
        // Envelopes only flow while a run is alive, so anything that is not
        // an ending means the agent is busy. Only the main run's envelopes
        // own the flag: a backgrounded subagent can end after the main
        // run's Done, and the session must stay idle until the next prompt.
        // Sdk mode runs many turns and no driver has to remember to clear a
        // flag between them.
        if envelope.is_chat_turn() {
            totals.working = !matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. });
        }
        // Each run ending carries that run's whole bill, subagents and
        // compaction included, so summing them lands on the exact session
        // total. A failed run paid for its rounds too. Summing `TurnComplete`
        // would miss compaction. A subagent's own ends are in its parent's,
        // and its gauge is not the session's.
        if envelope.subagent.is_some() {
            return;
        }
        match event {
            AgentEvent::Done {
                usage,
                cost,
                context_size,
                context_window,
                ..
            } => {
                totals.usage += *usage;
                add_cost(&mut totals.cost, *cost);
                totals.context_size = *context_size;
                totals.context_window = *context_window;
            }
            AgentEvent::Error { totals: run, .. } => {
                totals.usage += run.usage;
                add_cost(&mut totals.cost, run.cost);
            }
            AgentEvent::TurnComplete(turn) => {
                totals.context_size = turn.context_size.unwrap_or(totals.context_size);
                totals.context_window = turn.context_window;
            }
            _ => {}
        }
    }

    /// Install as what `maki.session.read` answers for the session with, until
    /// the session ends. `mode` is a callback because sdk mode and ACP can
    /// flip between build and plan mid-run.
    ///
    /// The title is the one the live session publishes, which a client can set.
    pub fn install(
        &self,
        handle: &EventHandle,
        meta: HeadlessMeta,
        mode: impl Fn() -> &'static str + Send + Sync + 'static,
    ) {
        let totals = Arc::clone(&self.0);
        let (session, focused) = (meta.id.id(), meta.focused);
        let provider = Box::new(move || {
            let mode = mode();
            let totals = lock(&totals);
            serde_json::to_value(SessionSnapshot {
                id: meta.id.to_string(),
                cwd: meta.cwd.clone(),
                title: live_header(session).map(|header| header.title.clone()),
                model: meta.model.clone(),
                mode,
                thinking: None,
                fast: None,
                status: if totals.working {
                    STATUS_WORKING
                } else {
                    STATUS_IDLE
                },
                focused: meta.focused,
                updated_at: maki_storage::now_epoch(),
                queue: None,
                usage: totals.usage,
                context_size: totals.context_size,
                context_window: Some(totals.context_window),
                cost: totals.cost,
            })
            .map_err(|e| e.to_string())
        });
        handle.install_session_snapshot(session, provider, focused);
    }
}

#[cfg(test)]
mod tests {
    use maki_agent::{DoneReason, RunTotals, SubagentInfo, TurnCompleteEvent};
    use maki_providers::Message;

    use super::*;

    const FIRST_TURN_INPUT: u32 = 1_000;
    const SECOND_TURN_INPUT: u32 = 400;
    const TURN_COST: f64 = 0.25;
    const WINDOW: u32 = 200_000;
    const GROWS_MSG: &str = "session totals add up across turns, they never restart at one turn";
    const WORKING_MSG: &str = "a second turn has to read as working again";

    fn envelope(event: AgentEvent) -> Envelope {
        Envelope {
            event,
            subagent: None,
            run_id: 0,
        }
    }

    /// Carries no usage or cost of its own, so a fold that summed these instead
    /// of `Done` would leave the totals empty and fail below.
    fn turn_complete(context_size: u32) -> Envelope {
        envelope(AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message: Message::user("go".into()),
            usage: TokenUsage::default(),
            model: String::new(),
            provider: Default::default(),
            cost: None,
            subsidised_list_cost: None,
            context_size: Some(context_size),
            context_window: WINDOW,
            stop_reason: None,
            duration_ms: 0,
            ttft_ms: None,
        })))
    }

    const SUB_TASK: &str = "toolu_sub";

    fn subagent(event: AgentEvent) -> Envelope {
        Envelope {
            event,
            subagent: Some(SubagentInfo {
                parent_tool_use_id: SUB_TASK.to_owned(),
                name: "sub".to_owned(),
                prompt: None,
                model: None,
                opts: None,
                answer_tx: None,
                control: Arc::default(),
                parent_call: None,
                plugin: None,
            }),
            run_id: 0,
        }
    }

    fn done_event(input: u32, window: u32) -> AgentEvent {
        AgentEvent::Done {
            usage: TokenUsage {
                input: u64::from(input),
                ..Default::default()
            },
            cost: Some(TURN_COST),
            list_cost: None,
            context_size: input,
            context_window: window,
            num_turns: 1,
            reason: DoneReason::EndTurn,
        }
    }

    fn done(input: u32) -> Envelope {
        envelope(done_event(input, WINDOW))
    }

    /// Sdk mode serves many turns on one session, so `Done` is a turn boundary
    /// and not the end. Totals have to keep climbing and the status has to come
    /// back to life on turn two, with no driver clearing anything by hand.
    #[test]
    fn totals_grow_and_status_revives_across_turns() {
        let snapshot = HeadlessSnapshot::default();

        snapshot.observe(&turn_complete(FIRST_TURN_INPUT));
        assert!(lock(&snapshot.0).working);
        snapshot.observe(&done(FIRST_TURN_INPUT));
        assert!(!lock(&snapshot.0).working);

        snapshot.observe(&turn_complete(SECOND_TURN_INPUT));
        assert!(lock(&snapshot.0).working, "{WORKING_MSG}");
        snapshot.observe(&done(SECOND_TURN_INPUT));

        let totals = lock(&snapshot.0);
        assert!(!totals.working);
        assert_eq!(
            totals.usage.input,
            u64::from(FIRST_TURN_INPUT + SECOND_TURN_INPUT),
            "{GROWS_MSG}"
        );
        assert_eq!(totals.cost, Some(TURN_COST * 2.0), "{GROWS_MSG}");
        assert_eq!(totals.context_size, SECOND_TURN_INPUT);
    }

    #[test]
    fn failed_run_bill_joins_the_session_totals() {
        let snapshot = HeadlessSnapshot::default();
        snapshot.observe(&done(FIRST_TURN_INPUT));

        snapshot.observe(&envelope(AgentEvent::Error {
            message: String::new(),
            auth: false,
            totals: RunTotals {
                usage: TokenUsage {
                    input: u64::from(SECOND_TURN_INPUT),
                    ..Default::default()
                },
                cost: Some(TURN_COST),
                list_cost: None,
            },
        }));

        let totals = lock(&snapshot.0);
        assert!(!totals.working);
        assert_eq!(
            totals.usage.input,
            u64::from(FIRST_TURN_INPUT + SECOND_TURN_INPUT)
        );
        assert_eq!(totals.cost, Some(TURN_COST * 2.0));
        assert_eq!(totals.context_size, FIRST_TURN_INPUT);
    }

    /// The parent run owns the session's gauge, status and bill. A
    /// subagent's ending changes none of them, least of all late: a
    /// backgrounded subagent can finish only after the main run's `Done`.
    /// Its spend is in its parent's run ending already.
    #[test]
    fn subagent_endings_leave_the_gauge_status_and_bill_alone() {
        const SUB_SIZE: u32 = 9_100;
        const SUB_WINDOW: u32 = 128_000;

        let snapshot = HeadlessSnapshot::default();
        snapshot.observe(&turn_complete(FIRST_TURN_INPUT));
        snapshot.observe(&subagent(done_event(SUB_SIZE, SUB_WINDOW)));

        {
            let totals = lock(&snapshot.0);
            assert!(totals.working, "the parent run still runs");
            assert_eq!(totals.usage.input, 0, "its parent's run bills the subagent");
            assert_eq!(totals.context_size, FIRST_TURN_INPUT);
            assert_eq!(totals.context_window, WINDOW);
        }

        snapshot.observe(&done(FIRST_TURN_INPUT));
        assert!(!lock(&snapshot.0).working);

        // The idle session now only takes envelopes from the backgrounded
        // subagent. None of them may wake it or retarget its gauge.
        snapshot.observe(&subagent(done_event(SUB_SIZE, SUB_WINDOW)));
        snapshot.observe(&subagent(AgentEvent::TurnComplete(Box::new(
            TurnCompleteEvent {
                message: Message::user("sub go".into()),
                usage: TokenUsage::default(),
                model: String::new(),
                provider: Default::default(),
                cost: None,
                subsidised_list_cost: None,
                context_size: Some(SUB_SIZE),
                context_window: SUB_WINDOW,
                stop_reason: None,
                duration_ms: 0,
                ttft_ms: None,
            },
        ))));

        // A moved task hands its transcript to the chat with no subagent tag.
        snapshot.observe(&envelope(AgentEvent::SubagentHistory {
            tool_use_id: SUB_TASK.to_owned(),
            messages: Vec::new(),
        }));

        let totals = lock(&snapshot.0);
        assert!(!totals.working, "nothing prompts, the session stays idle");
        assert_eq!(totals.context_size, FIRST_TURN_INPUT);
        assert_eq!(totals.context_window, WINDOW);
    }
}
