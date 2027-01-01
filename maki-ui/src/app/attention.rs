//! What the user has to hear of a session: that it waits on him, and how its last run went.

use maki_protocol::{CompactionStage, RunCause, RunOutcome, SessionEvent, SessionView};
use maki_providers::{ContentBlock, EMPTY_RESPONSE_MARKER, Message, Role};

use super::App;
use crate::components::Overlay;
use crate::terminal::ProgramState;

const NOTIFICATION_PREVIEW_CHARS: usize = 200;

/// What a session waits on the user for. The one list of prompts: the
/// `needs_input` status, the notifier, the OSC 7501 report and the `attention`
/// plugins read all come from [`App::attention`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Attention {
    Permission { tool: Option<String> },
    Authentication,
    PackReview,
    PlanReady,
    Question,
}

impl Attention {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Permission { .. } => "Permission requested",
            Self::Authentication => "Authentication required",
            Self::PackReview => "Package review",
            Self::PlanReady => "Plan ready",
            Self::Question => "Question requested",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::Permission { tool: Some(tool) } => format!("Permission requested: {tool}"),
            Self::Permission { tool: None } => "Permission requested".into(),
            Self::Authentication => "Authentication required".into(),
            Self::PackReview => "Package changes to review".into(),
            Self::PlanReady => "Plan ready".into(),
            Self::Question => "Question requested".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Notification {
    TurnComplete { response: Option<String> },
    Attention(Attention),
    AgentError { message: String },
}

impl Notification {
    /// Prompts blocking the agent outrank turn completions.
    pub(crate) fn is_urgent(&self) -> bool {
        matches!(self, Self::Attention(_))
    }

    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::TurnComplete { .. } => "Turn complete",
            Self::Attention(attention) => attention.reason(),
            Self::AgentError { .. } => "Agent error",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::TurnComplete { response } => response
                .clone()
                .unwrap_or_else(|| "Agent turn complete".into()),
            Self::Attention(attention) => attention.message(),
            Self::AgentError { message } => message.clone(),
        }
    }

    pub(crate) fn error_completion() -> Self {
        Self::AgentError {
            message: "Agent stopped with an error".into(),
        }
    }
}

/// Lazy, so a huge response only costs the first `NOTIFICATION_PREVIEW_CHARS`
/// characters.
fn notification_preview<'a>(chunks: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut preview: String = chunks
        .flat_map(str::split_whitespace)
        .enumerate()
        .flat_map(|(i, word)| (i > 0).then_some(' ').into_iter().chain(word.chars()))
        .take(NOTIFICATION_PREVIEW_CHARS)
        .collect();
    if preview.ends_with(' ') {
        preview.pop();
    }
    (!preview.is_empty()).then_some(preview)
}

fn normalize_preview(text: &str) -> Option<String> {
    notification_preview(std::iter::once(text))
}

/// The marker history keeps for a reply without text is nothing to quote.
pub(super) fn turn_response(message: &Message) -> Option<String> {
    if message.has_tool_calls() {
        return None;
    }

    notification_preview(message.content.iter().filter_map(|block| match block {
        ContentBlock::Text { text } if text != EMPTY_RESPONSE_MARKER => Some(text.as_str()),
        _ => None,
    }))
}

impl App {
    /// The most pressing prompt first. A permission prompt has a tool blocked
    /// on it, and a plan form only waits once its turn is over, while the
    /// package review takes the keys as soon as it opens.
    pub(crate) fn attention(&self) -> Option<Attention> {
        if let Some(tool) = self.permission_prompt.tool() {
            let tool = (!matches!(tool, maki_config::ToolKey::Wildcard))
                .then(|| normalize_preview(&tool.to_string()))
                .flatten();
            return Some(Attention::Permission { tool });
        }
        if !self.host_forms.is_empty() {
            return Some(Attention::Question);
        }
        if self.turn_awaits_auth() {
            return Some(Attention::Authentication);
        }
        if self.pack_review.is_open() {
            return Some(Attention::PackReview);
        }
        if self.plan_form_open() {
            return Some(Attention::PlanReady);
        }
        self.float_mgr.needs_input().then_some(Attention::Question)
    }

    pub(crate) fn awaiting_input(&self) -> bool {
        self.attention().is_some()
    }
}

/// A waiting session carries what it waits on, so the two cannot disagree,
/// and a status diff also sees one prompt follow another with no gap between
/// them.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum SessionStatus {
    Working,
    NeedsInput(Attention),
    Idle,
}

impl SessionStatus {
    /// Background work keeps the session working, like the status bar, so a
    /// picker never flashes finished while a result is still to come.
    pub(crate) fn of(app: &App) -> Self {
        match app.attention() {
            Some(attention) => Self::NeedsInput(attention),
            None if app.is_working() => Self::Working,
            None => Self::Idle,
        }
    }

    pub(crate) fn attention(&self) -> Option<&Attention> {
        match self {
            Self::NeedsInput(attention) => Some(attention),
            Self::Working | Self::Idle => None,
        }
    }
}

enum PendingCompletion {
    WaitingForQueueDrain(Notification),
    Due(Notification),
}

#[derive(Default)]
pub(crate) struct RunNotificationState {
    response_candidate: Option<String>,
    pending_completion: Option<PendingCompletion>,
    last_attention: Option<Attention>,
    pub(crate) outcome: Option<ProgramState>,
}

impl RunNotificationState {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// `event` is of the run the tab follows.
    pub(crate) fn follow(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Steered { item: Some(_), .. } => self.on_prompt_read(),
            SessionEvent::RunStarted {
                cause: RunCause::Prompt { items },
                ..
            } if !items.is_empty() => self.on_prompt_read(),
            SessionEvent::MessageCommitted(committed)
                if committed.message.role == Role::Assistant =>
            {
                self.response_candidate = turn_response(&committed.message);
            }
            // The summary is a reply no message commits.
            SessionEvent::Compaction {
                stage: CompactionStage::Done { summary, .. },
            } => self.response_candidate = normalize_preview(summary),
            SessionEvent::RunEnded { outcome, .. } => {
                self.on_run_ended(matches!(outcome, RunOutcome::Error(_)));
            }
            // A failure no run was open to carry.
            SessionEvent::SessionEnded {
                failure: Some(_), ..
            } => self.on_run_ended(true),
            _ => {}
        }
    }

    /// The tab never heard the events behind `view`, only where they led.
    pub(crate) fn resync(&mut self, view: &SessionView) {
        let last = view.root.transcript.last();
        let reply = last.filter(|told| told.message.role == Role::Assistant);
        self.response_candidate = reply.and_then(|reply| turn_response(&reply.message));
    }

    /// A run starts with a prompt, or takes one at a turn boundary.
    fn on_prompt_read(&mut self) {
        self.response_candidate = None;
        self.pending_completion = None;
        self.outcome = None;
    }

    fn on_run_ended(&mut self, failed: bool) {
        let response = self.response_candidate.take();
        let (outcome, notification) = if failed {
            (ProgramState::Error, Notification::error_completion())
        } else {
            (ProgramState::Done, Notification::TurnComplete { response })
        };
        self.outcome = Some(outcome);
        self.pending_completion = Some(PendingCompletion::WaitingForQueueDrain(notification));
    }

    pub(crate) fn on_drain(&mut self) {
        self.pending_completion = match self.pending_completion.take() {
            Some(PendingCompletion::WaitingForQueueDrain(notification)) => {
                Some(PendingCompletion::Due(notification))
            }
            pending => pending,
        };
    }

    pub(crate) fn on_manual_exit(&mut self) {
        self.pending_completion = None;
    }

    /// True between a run's end and the queue draining. An exit must
    /// not fire in that window: a queued follow-up may still start a new run.
    pub(crate) fn waiting_for_drain(&self) -> bool {
        matches!(
            self.pending_completion,
            Some(PendingCompletion::WaitingForQueueDrain(_))
        )
    }

    pub(crate) fn reconcile(&mut self, status: &SessionStatus) -> Option<Notification> {
        let settled = *status == SessionStatus::Idle;
        let attention = status.attention();
        let prompt = if attention == self.last_attention.as_ref() {
            None
        } else {
            self.last_attention = attention.cloned();
            attention.cloned().map(Notification::Attention)
        };
        // A turn can end while work goes on, and queued input or a background
        // task may wake the agent again. So the completion waits until the
        // session waits on the user (see `App::is_working`), and new work
        // drops it.
        let completion = match self.pending_completion.take() {
            Some(PendingCompletion::Due(notification)) if settled => Some(notification),
            pending => {
                self.pending_completion = pending;
                None
            }
        };
        prompt.or(completion)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{
        MOVED_ID, answer_permission, app_with_moved_call, ask_tool_permission, end_moved_call,
        end_turn, open_question_float, streaming_app, test_app,
    };
    use maki_agent::TaskEnd;
    use maki_protocol::{
        CommittedMessage, DoneReason, EndReason, Failure, FailureKind, MessageId, RunId,
        SessionTotals,
    };
    use test_case::test_case;

    const SUMMARY: &str = "The build is green, the docs are left.";
    const OBSERVATION: &str = "failed";
    const RUN: &str = "run-1";
    const MESSAGE: &str = "message-1";
    const ASKED_TOOL: &str = "bash";
    const OTHER_TOOL: &str = "write";
    const SHELL_RESULT: &str = "command finished";

    fn run_ended() -> SessionEvent {
        SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome: RunOutcome::Done {
                reason: DoneReason::EndTurn,
                num_turns: 1,
            },
            spent: SessionTotals::default(),
        }
    }

    fn due_completion() -> RunNotificationState {
        let mut state = RunNotificationState::default();
        state.follow(&run_ended());
        state.on_drain();
        state
    }

    #[test]
    fn outcome_survives_drain_and_clears_on_next_run() {
        let mut state = due_completion();
        assert_eq!(state.outcome, Some(ProgramState::Done));
        state.on_prompt_read();
        assert_eq!(state.outcome, None);
    }

    fn reply(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            ..Message::user(text.into())
        }
    }

    /// The notification quotes the reply the turn ended with, unless that one
    /// said nothing.
    #[test_case(reply(SHELL_RESULT), Some(SHELL_RESULT) ; "a_reply")]
    #[test_case(Message::empty_marker(), None ; "an_empty_reply")]
    fn the_last_reply_is_what_a_completion_says(last: Message, quoted: Option<&str>) {
        let mut state = RunNotificationState::default();
        for message in [reply(OBSERVATION), last] {
            state.follow(&SessionEvent::MessageCommitted(CommittedMessage {
                id: MessageId(MESSAGE.into()),
                message: message.into(),
            }));
        }
        state.follow(&run_ended());
        state.on_drain();
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete {
                response: quoted.map(str::to_owned)
            })
        );
    }

    /// No message commits the summary, and it is all a `/compact` has to say.
    #[test]
    fn the_summary_is_what_a_compaction_says() {
        let mut state = RunNotificationState::default();
        state.follow(&SessionEvent::Compaction {
            stage: CompactionStage::Done {
                context_size_before: 0,
                context_size_after: 0,
                context_window: 0,
                summary: SUMMARY.into(),
                duration_ms: 0,
                plugin: None,
            },
        });
        state.follow(&run_ended());
        state.on_drain();
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete {
                response: Some(SUMMARY.into())
            })
        );
    }

    fn failure() -> Failure {
        Failure {
            kind: FailureKind::Other,
            message: OBSERVATION.into(),
        }
    }

    /// A failure no run was open to carry ends the session, and the user hears
    /// of it like of a failed run.
    #[test_case(SessionEvent::RunEnded { run: RunId(RUN.into()), outcome: RunOutcome::Error(failure()), spent: SessionTotals::default() } ; "in_a_run")]
    #[test_case(SessionEvent::SessionEnded { reason: EndReason::Failed, failure: Some(failure()), totals: SessionTotals::default() } ; "outside_any_run")]
    fn a_failure_is_what_a_completion_says(failed: SessionEvent) {
        let mut state = RunNotificationState {
            response_candidate: Some(SUMMARY.into()),
            ..RunNotificationState::default()
        };
        state.follow(&failed);
        assert_eq!(state.outcome, Some(ProgramState::Error));
        assert!(state.waiting_for_drain());
        state.on_drain();
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::error_completion())
        );
    }

    #[test]
    fn completion_waits_for_queue_drain() {
        let mut state = RunNotificationState {
            response_candidate: Some("done".into()),
            ..RunNotificationState::default()
        };
        state.follow(&run_ended());
        assert!(state.waiting_for_drain());
        assert_eq!(state.reconcile(&SessionStatus::Idle), None);
        state.on_drain();
        assert!(!state.waiting_for_drain());
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete {
                response: Some("done".into())
            })
        );
    }

    #[test_case(false, true ; "fires_once_the_session_settles")]
    #[test_case(true, false ; "new_work_drops_it")]
    fn due_completion_waits_while_the_session_works(new_work: bool, fires: bool) {
        let mut state = due_completion();
        assert_eq!(state.reconcile(&SessionStatus::Working), None);
        if new_work {
            state.on_prompt_read();
        }
        assert_eq!(state.reconcile(&SessionStatus::Idle).is_some(), fires);
        assert_eq!(state.reconcile(&SessionStatus::Idle), None);
    }

    /// A background task can ask something after the turn ended. The turn
    /// still notifies once the user answers and the work is done.
    #[test]
    fn prompt_wins_over_completion_and_is_not_repeated_unchanged() {
        let waiting = SessionStatus::NeedsInput(Attention::Question);
        let mut state = due_completion();
        assert_eq!(
            state.reconcile(&waiting),
            Some(Notification::Attention(Attention::Question))
        );
        assert_eq!(state.reconcile(&waiting), None);
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete { response: None })
        );
    }

    /// A turn that moved a call out is not over for the user: the session
    /// picker keeps its spinner until the task ends, with no "finished"
    /// flash in between.
    #[test]
    fn a_session_stays_working_while_its_background_task_runs() {
        let (mut app, _buf) = app_with_moved_call();
        end_turn(&mut app);
        assert_eq!(SessionStatus::of(&app), SessionStatus::Working);
        end_moved_call(&mut app, MOVED_ID, TaskEnd::Finished, Some(SHELL_RESULT));
        assert_eq!(SessionStatus::of(&app), SessionStatus::Idle);
    }

    /// The next permission prompt opens the moment one is answered, so the
    /// session never leaves `needs_input` in between. Only a status that
    /// names the prompt tells a plugin the session waits on something new.
    #[test_case(OTHER_TOOL, true ; "another_tool_is_a_new_status")]
    #[test_case(ASKED_TOOL, false ; "the_same_tool_reads_the_same")]
    fn a_prompt_right_behind_an_answered_one(next_tool: &str, changed: bool) {
        let mut app = test_app();
        ask_tool_permission(&mut app, ASKED_TOOL);
        let before = SessionStatus::of(&app);
        answer_permission(&mut app);
        ask_tool_permission(&mut app, next_tool);
        assert_eq!(SessionStatus::of(&app) != before, changed);
    }

    /// The question tool asks mid-turn. The user has to hear about it, not
    /// just see a spinner.
    #[test]
    fn a_question_outranks_the_turn_that_asks_it() {
        let mut app = streaming_app();
        assert_eq!(SessionStatus::of(&app), SessionStatus::Working);
        open_question_float(&mut app);
        assert_eq!(
            SessionStatus::of(&app),
            SessionStatus::NeedsInput(Attention::Question)
        );
    }
}
