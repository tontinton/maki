//! The `SessionApi` contract, one [`Case`] per behaviour. Each runs on a host
//! built with [`Case::settings`], whose sessions answer from
//! [`Case::script`]. Nothing here sleeps: a case waits for the event it
//! needs, and a held response stands in for a slow model. Run the cases on
//! tokio's paused clock, so a `deny_after` passes as soon as the host idles.

use std::collections::HashMap;
use std::fs;
use std::mem;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::slice;
use std::time::Duration;

use futures::future::join;
use futures::{FutureExt, StreamExt};
use maki_agent::permissions::PermissionAnswer as AgentAnswer;
use maki_agent::{Cutter, EndReason as ControlEnd};
use maki_config::UnattendedAsks;
use maki_protocol::{
    ApiError, Ask, AskAnswer, AskId, AskKinds, AskResolver, Attendance, BackgroundMode, BtwId,
    BtwUpdate, CancelTarget, ClientInfo, ClientKind, Command, CommandAck, CommandKey, ConfigChange,
    Cursor, CursorSide, DoneReason, DraftWriters, DropReason, EndReason, EventStream,
    ExcludedTools, ListFilter, LogEpoch, McpServerConfig, MessageId, Mode, OpenSession, Origin,
    PermissionAnswer, PermissionAsk, PermissionRule, Policy, PromptInput, QuestionMode,
    QueueItemId, RejectCode, ResumePoint, RuleEffect, RuleLayer, RunCause, RunId, RunOutcome, Seq,
    Sequenced, SessionApi, SessionEvent, SessionId, SessionInfo, SessionSummary, SessionTotals,
    SessionView, ShellId, StartConfig, SteerKind, StopReason, SubagentEnd, SubagentStatus,
    SubscribeRequest, Subscriber, Subscription, SubscriptionId, TaskEnd, ToolCall, ToolCallId,
    ToolStatus, UiEvent, UiRequest, UiSupport, WinId, feature,
};
use maki_providers::{Message, Role};
use maki_storage::id::MakiId;
use serde_json::json;
use tokio::task::unconstrained;

use super::EXCLUDED_MODEL;
use super::provider::Turn;
use super::tools::{
    ANSWERABLE_FIELD, DELEGATE_TOOL, DETACHED_RAN, DETACHED_RECEIPT, DETACHED_TOOL, DetachedEnd,
    END_FIELD, GUARDED_RAN, GUARDED_TOOL, HOLD_TOOL, INQUIRE_TOOL, LINES_FIELD, LIVE_LINES,
    LIVE_TOOL, MESSAGE_TOOL, NO_ANSWER, OUTLIVE_TOOL, Outliving, STOPPED, SUBAGENT_CALL,
    SUBAGENT_FIELD, TARGET_FIELD, UNDER_FIELD, subagent_options, took,
};
use super::ui::{
    BIND_KEY, BROADCAST_KEY, CALL_KEY, FLASH_KEY, FLOAT_KEY, REFUSED, hint, keymap, plugin_command,
};
use crate::host::HostSettings;

const FIRST: &str = "k-1";
const SECOND: &str = "k-2";
const THIRD: &str = "k-3";
const FOURTH: &str = "k-4";
const FIFTH: &str = "k-5";
const SIXTH: &str = "k-6";
const SEVENTH: &str = "k-7";
const NEVER_QUEUED: &str = "k-never-queued";
const PROMPT: &str = "do the thing";
const FOLLOW_UP: &str = "and the docs too";
const DRAFT: &str = "half a thought";
const REPLY: &str = "done";
const THINKING: &str = "thinking it over";
const GUARDED_CALL: &str = "toolu_guarded";
const SECOND_GUARDED_CALL: &str = "toolu_guarded_again";
const DELEGATE_CALL: &str = "toolu_delegate";
const HELD_CALL: &str = "toolu_held";
const LIVE_CALL: &str = "toolu_live";
const MOVED_CALL: &str = "toolu_moved";
const OTHER_MOVED_CALL: &str = "toolu_moved_too";
const MESSAGE_CALL: &str = "toolu_message";
const COLOR: &str = "red";
/// What streams before the provider fails and the agent retries.
const PARTIAL: &str = "half an answer";
const REFUSAL: &str = "refusal";
const UNKNOWN_CALL: &str = "toolu_never_made";
const UNKNOWN_CHILD: &str = "a child nobody announced";
const UNKNOWN_MESSAGE: &str = "a message nobody committed";
const MCP_NAME: &str = "client-tools";
const MCP_COMMAND: &str = "client-tools-server";
const MCP_URL: &str = "https://mcp.example.com";
const TARGET: &str = "notes.txt";
const CLIENT: &str = "api-suite";
const TYPE_FIELD: &str = "type";
const FUTURE_COMMAND: &str = "_sh.maki/from_a_newer_client";
const SHELL_COMMAND: &str = "ls";
const OPEN_FAILED: &str = "opening a session must succeed";
const SUBSCRIBE_FAILED: &str = "subscribing must succeed";
const SEND_FAILED: &str = "the command must be accepted";
const CLOSE_FAILED: &str = "closing an open session must succeed";
const DETACH_FAILED: &str = "detaching an attached subscription must succeed";
const STREAM_ENDED: &str = "the stream ended before the event the case waits for";
const SEQ_NOT_INCREASING: &str = "live events carry increasing seqs";
const NO_SUCH_CALL: &str = "the run reported no such call";
const NOT_ASKED: &str = "the run ended without asking";
const NO_CATCH_UP: &str = "a subscription starts with its catch-up";
const LIST_FAILED: &str = "listing live sessions must succeed";
const NOT_LISTED: &str = "a live session is listed";
const NO_END_TIME: &str = "a subagent that ended says when, never before its start";
const RACE_UNDECIDED: &str = "exactly one answer wins the race";
const RESUME_DIVERGED: &str = "a resume folds to the view of a client that stayed";
const STALE_EPOCH: &str = "an epoch of another host";
const DRAFT_KEY: &str = "draft";
const SUMMARY: &str = "what happened so far";
const ELSEWHERE: &str = "elsewhere";
const COMMANDS_DIR: &str = ".maki/commands";
const REVIEW_FILE: &str = "review.md";
const REVIEW_BODY: &str = "Review $ARGUMENTS";
const REVIEW_NAME: &str = "project:review";
const REVIEW_COMMAND: &str = "/project:review src";
const REVIEWED: &str = "Review src";
const COMPACT_NAME: &str = "compact";
const COMPACT_COMMAND: &str = "/compact";
const THINKING_SETTING: &str = "high";
const BAD_THINKING: &str = "lots";
const BAD_ID: &str = "not a session id";
const WRITE_FAILED: &str = "the case sets up its folder";
const NO_CONFIG: &str = "a session announces its config";
const NOT_EXPANDED: &str = "the host expands the command before the model reads it";
const NOT_ONE_END: &str = "each queued item ends with exactly one terminal fact";
const NOT_MOVED: &str = "a moved item lands right before the one it names, or last";
const NOT_STEERED: &str = "a prompt queued behind a run joins it at its next turn boundary";
const NOT_READ: &str = "the model reads a prompt that joined its run, under its key";
const NOT_BATCHED: &str = "prompts that queued up behind a run go out as one run";
const NOT_JOINED: &str = "a steer joins the run in flight whatever its mode";
const NOT_MARKED: &str = "the fold tells a steer from a prompt";
const CUT_BY_REMOVE: &str = "a remove never cuts the run that took its item";
const SPEND_HIDDEN: &str = "a resumed session shows what it spent before from the first event";
const NOT_ITS_AUDIENCE: &str = "plugin ui reaches only the clients it is for";
const CALL_PARKED: &str = "a call no attached client can answer is refused at once";
const UI_LOGGED: &str = "plugin ui is never logged, so no catch-up holds it";
const LISTS_LOST: &str = "the plugins' lists come back with the prefix";
const REPLAYED: &str = "attend changes the subscription without a replay";
const NOT_REANNOUNCED: &str = "clients announces the sender's new attendance";
const PROMPT_UNNAMED: &str = "a prompt's message has its queue item's id";
const IDS_CHANGED: &str = "a reopen announces the ids the session had";
const RESEND_ACTED: &str = "a prompt resent after a reopen acts no more";
const MCP_DROPPED: &str = "an MCP server the host would not run is refused at open";
const TITLE: &str = "fix the login";
const RAW_TITLE: &str = "  fix\n the\x1b login ";
const BLANK_TITLE: &str = " \n\x07";
const NOT_STORED: &str = "what a client set is there at the next open";
const NO_PLANS: &str = "a plan file is in a folder";
const THE_MODE_LEADS: &str = "in plan mode the plan file is the one of the mode";
const FORGOTTEN_ONCE: &str = "a task nobody has any more is forgotten without a word";
const NOT_ADVERTISED: &str = "the host advertises what it runs";
const NOT_LIVE: &str = "the output arrived while the call ran";
const TRANSCRIPT_DIVERGED: &str = "the folded transcript differs from the stored history";
const CAP_LOST: &str = "a resume keeps the context window the session was capped to";
const BTW_ID: &str = "btw-1";
const BTW_QUESTION: &str = "what did the last turn change";
const BTW_NOT_OURS: &str = "a side question's updates name who asked it";
const BTW_NOT_ENDED: &str = "a cancel is the last word of the side question it stops";
const NOT_ONE_FINAL: &str = "a moved call ends exactly once";
const NOT_LISTED_WHILE_IT_RAN: &str =
    "the background list names a moved call from its move to its end, and no longer";
const BACKGROUND_LOST: &str = "a client that attaches later folds the same background work";
const NOT_ANNOUNCED: &str = "a subagent is announced as it opens";
const ENDED_WITH_ITS_RUN: &str = "the run's end leaves this subagent running";
const WRONG_CLIENT: &str = "an ask follows every client that gave the work, not the open run";
const LOOSENED: &str = "no later message makes a subagent's asks allowed unseen again";
const NOT_SWITCHED: &str = "a client that switches settles the asks of its own work alone";
const QUESTION_LOST: &str = "a background question outlives the runs that end meanwhile";
const ANSWER_LOST: &str = "the answer reaches the subagent that asked";
const NOT_WOKEN: &str = "a result wakes the idle session once, in a run nobody sent";
const NOT_TOLD_ONCE: &str = "the model reads each result once";
const ASK_IGNORED: &str = "no run starts by itself while the user is asked something";
const HOLD_IGNORED: &str = "no run starts by itself while a client holds wakes";
const ENDED_TOO_LATE: &str = "a session's end ends its background work first";
const CONTEXT_CAP: u32 = 50_000;
/// Any window: the scripted plugin only closes it.
const WINDOW: WinId = WinId(0);
/// Long on the scripted model's clock, which the paused runtime skips.
const DENY_AFTER: Duration = Duration::from_secs(10 * 60);
/// Small, so a subscriber that stops reading overflows in a few commands.
const SLOW_FEED_CAPACITY: usize = 8;

/// The behaviours every `SessionApi` host must show.
#[derive(Debug, Clone, Copy)]
pub enum Case {
    PromptRunEndsWithTotals,
    KeyActsOnce,
    CancelQueuedItemThenRun,
    PermissionIsForwarded,
    AutoAllowPersistsNothing,
    SubagentAskCarriesOrigin,
    NestedAskWithoutChannelIsDenied,
    EndInputDrainsTheQueue,
    DetachIsFinal,
    UnknownCommandIsUnsupported,
    DraftKeepsItsWriters,
    TitleIsTheSessions,
    FolderIsTheSessions,
    PlanFileIsNoGrant,
    ForgottenTaskStaysGone,
    SeveralSubscribersShareOneLog,
    AnswerRaceFirstWins,
    AutoAllowAnswersOnlyItsOwnRuns,
    UnattendedAskWaits,
    UnrenderedAskWaits,
    UnattendedAskDeniedAfter,
    DroppedStreamRebinds,
    ResumeFromEverySeq,
    SlowSubscriberResumes,
    ProposedIdIsKept,
    StartConfigApplies,
    ResumeRunsWhereTheClientIs,
    ModelPolicyIsEnforced,
    SlashCommandsExpandOnTheHost,
    EveryItemEndsOnce,
    QueueMoveNamesItsPlace,
    UiGoesToItsAudience,
    PluginListsSurviveAReconnect,
    AttendReroutesAPendingAsk,
    RebindAppliesItsAttendance,
    IdsSurviveAReopen,
    ForkCutsWhereAsked,
    CancelToolStopsOneCall,
    CancelToolStopsItsSubagent,
    CancelToolStopsANestedSubagent,
    CancelAllCutsTheSubagent,
    CancelSubagentStopsIt,
    SubagentSendReachesIt,
    McpServersAreCheckedAtOpen,
    QueuedPromptSteersTheRun,
    QueuedPromptsShareOneRun,
    SteerJoinsTheRun,
    RemoveNeverCutsTheRun,
    LiveOutputStreamsWhileQuiet,
    RetryAndCancelKeepTheTranscript,
    DeclinedReplyIsTakenBack,
    ConfigChangesApply,
    BtwRunsBesideTheSession,
    McpToggleNeedsServers,
    MovedCallFinishes,
    MovedCallIsCancelled,
    MovedCallIsLost,
    MovedCallEndsAsItMoves,
    MovedCallEndsWithItsSession,
    CancelSubagentStopsAPluginSession,
    CancelSubagentStopsANestedSession,
    AutoRunNeverAllowsAMovedSubagent,
    AutoRunNeverAllowsANestedSubagent,
    AutoRunNeverAllowsAPluginSession,
    AutoRunNeverAllowsAGoneClientsSubagent,
    AutoAllowCoversItsMovedSubagent,
    AutoAllowCoversItsNestedSubagent,
    AutoAllowLeavesAPluginSession,
    GoneAutoAllowAllowsNothing,
    InteractiveMessageEndsAutoAllow,
    ModelMessageEndsAutoAllow,
    AutoAllowMessageLoosensNothing,
    AttendCoversItsBackgroundAsk,
    RebindCoversItsBackgroundAsk,
    BackgroundQuestionFollowsItsClient,
    BackgroundQuestionOutlivesAnotherRun,
    ResultWakesAnIdleSession,
    PromptSentFirstTakesTheResultAlong,
    HoldPutsWakesOff,
    AskPutsWakesOff,
    PromptsTypedInAWokenRunJoinIt,
    RequestedCompactionRunsBeforeTheWake,
    CancelStopsAWokenRun,
}

/// Runs a test once per [`Case`], which the caller has in scope, so a case
/// added here runs on every host that runs the suite.
#[macro_export]
macro_rules! every_case {
    ($(#[$attr:meta])* async fn $name:ident($case:ident: Case) $body:block) => {
        #[test_case::test_case(Case::PromptRunEndsWithTotals ; "prompt_run_ends_with_totals")]
        #[test_case::test_case(Case::KeyActsOnce ; "key_acts_once")]
        #[test_case::test_case(Case::CancelQueuedItemThenRun ; "cancel_queued_item_then_run")]
        #[test_case::test_case(Case::PermissionIsForwarded ; "permission_is_forwarded")]
        #[test_case::test_case(Case::AutoAllowPersistsNothing ; "auto_allow_persists_nothing")]
        #[test_case::test_case(Case::SubagentAskCarriesOrigin ; "subagent_ask_carries_origin")]
        #[test_case::test_case(Case::NestedAskWithoutChannelIsDenied ; "nested_ask_without_channel_is_denied")]
        #[test_case::test_case(Case::EndInputDrainsTheQueue ; "end_input_drains_the_queue")]
        #[test_case::test_case(Case::DetachIsFinal ; "detach_is_final")]
        #[test_case::test_case(Case::UnknownCommandIsUnsupported ; "unknown_command_is_unsupported")]
        #[test_case::test_case(Case::DraftKeepsItsWriters ; "draft_keeps_its_writers")]
        #[test_case::test_case(Case::TitleIsTheSessions ; "title_is_the_sessions")]
        #[test_case::test_case(Case::FolderIsTheSessions ; "folder_is_the_sessions")]
        #[test_case::test_case(Case::PlanFileIsNoGrant ; "plan_file_is_no_grant")]
        #[test_case::test_case(Case::ForgottenTaskStaysGone ; "forgotten_task_stays_gone")]
        #[test_case::test_case(Case::SeveralSubscribersShareOneLog ; "several_subscribers_share_one_log")]
        #[test_case::test_case(Case::AnswerRaceFirstWins ; "answer_race_first_wins")]
        #[test_case::test_case(Case::AutoAllowAnswersOnlyItsOwnRuns ; "auto_allow_answers_only_its_own_runs")]
        #[test_case::test_case(Case::UnattendedAskWaits ; "unattended_ask_waits")]
        #[test_case::test_case(Case::UnrenderedAskWaits ; "unrendered_ask_waits")]
        #[test_case::test_case(Case::UnattendedAskDeniedAfter ; "unattended_ask_denied_after")]
        #[test_case::test_case(Case::DroppedStreamRebinds ; "dropped_stream_rebinds")]
        #[test_case::test_case(Case::ResumeFromEverySeq ; "resume_from_every_seq")]
        #[test_case::test_case(Case::SlowSubscriberResumes ; "slow_subscriber_resumes")]
        #[test_case::test_case(Case::ProposedIdIsKept ; "proposed_id_is_kept")]
        #[test_case::test_case(Case::StartConfigApplies ; "start_config_applies")]
        #[test_case::test_case(Case::ResumeRunsWhereTheClientIs ; "resume_runs_where_the_client_is")]
        #[test_case::test_case(Case::ModelPolicyIsEnforced ; "model_policy_is_enforced")]
        #[test_case::test_case(Case::SlashCommandsExpandOnTheHost ; "slash_commands_expand_on_the_host")]
        #[test_case::test_case(Case::EveryItemEndsOnce ; "every_item_ends_once")]
        #[test_case::test_case(Case::QueueMoveNamesItsPlace ; "queue_move_names_its_place")]
        #[test_case::test_case(Case::UiGoesToItsAudience ; "ui_goes_to_its_audience")]
        #[test_case::test_case(Case::PluginListsSurviveAReconnect ; "plugin_lists_survive_a_reconnect")]
        #[test_case::test_case(Case::AttendReroutesAPendingAsk ; "attend_reroutes_a_pending_ask")]
        #[test_case::test_case(Case::RebindAppliesItsAttendance ; "rebind_applies_its_attendance")]
        #[test_case::test_case(Case::IdsSurviveAReopen ; "ids_survive_a_reopen")]
        #[test_case::test_case(Case::ForkCutsWhereAsked ; "fork_cuts_where_asked")]
        #[test_case::test_case(Case::CancelToolStopsOneCall ; "cancel_tool_stops_one_call")]
        #[test_case::test_case(Case::CancelToolStopsItsSubagent ; "cancel_tool_stops_its_subagent")]
        #[test_case::test_case(Case::CancelToolStopsANestedSubagent ; "cancel_tool_stops_a_nested_subagent")]
        #[test_case::test_case(Case::CancelAllCutsTheSubagent ; "cancel_all_cuts_the_subagent")]
        #[test_case::test_case(Case::CancelSubagentStopsIt ; "cancel_subagent_stops_it")]
        #[test_case::test_case(Case::SubagentSendReachesIt ; "subagent_send_reaches_it")]
        #[test_case::test_case(Case::McpServersAreCheckedAtOpen ; "mcp_servers_are_checked_at_open")]
        #[test_case::test_case(Case::QueuedPromptSteersTheRun ; "queued_prompt_steers_the_run")]
        #[test_case::test_case(Case::QueuedPromptsShareOneRun ; "queued_prompts_share_one_run")]
        #[test_case::test_case(Case::SteerJoinsTheRun ; "steer_joins_the_run")]
        #[test_case::test_case(Case::RemoveNeverCutsTheRun ; "remove_never_cuts_the_run")]
        #[test_case::test_case(Case::LiveOutputStreamsWhileQuiet ; "live_output_streams_while_quiet")]
        #[test_case::test_case(Case::RetryAndCancelKeepTheTranscript ; "retry_and_cancel_keep_the_transcript")]
        #[test_case::test_case(Case::DeclinedReplyIsTakenBack ; "declined_reply_is_taken_back")]
        #[test_case::test_case(Case::ConfigChangesApply ; "config_changes_apply")]
        #[test_case::test_case(Case::BtwRunsBesideTheSession ; "btw_runs_beside_the_session")]
        #[test_case::test_case(Case::McpToggleNeedsServers ; "mcp_toggle_needs_servers")]
        #[test_case::test_case(Case::MovedCallFinishes ; "moved_call_finishes")]
        #[test_case::test_case(Case::MovedCallIsCancelled ; "moved_call_is_cancelled")]
        #[test_case::test_case(Case::MovedCallIsLost ; "moved_call_is_lost")]
        #[test_case::test_case(Case::MovedCallEndsAsItMoves ; "moved_call_ends_as_it_moves")]
        #[test_case::test_case(Case::MovedCallEndsWithItsSession ; "moved_call_ends_with_its_session")]
        #[test_case::test_case(Case::CancelSubagentStopsAPluginSession ; "cancel_subagent_stops_a_plugin_session")]
        #[test_case::test_case(Case::CancelSubagentStopsANestedSession ; "cancel_subagent_stops_a_nested_session")]
        #[test_case::test_case(Case::AutoRunNeverAllowsAMovedSubagent ; "auto_run_never_allows_a_moved_subagent")]
        #[test_case::test_case(Case::AutoRunNeverAllowsANestedSubagent ; "auto_run_never_allows_a_nested_subagent")]
        #[test_case::test_case(Case::AutoRunNeverAllowsAPluginSession ; "auto_run_never_allows_a_plugin_session")]
        #[test_case::test_case(Case::AutoRunNeverAllowsAGoneClientsSubagent ; "auto_run_never_allows_a_gone_clients_subagent")]
        #[test_case::test_case(Case::AutoAllowCoversItsMovedSubagent ; "auto_allow_covers_its_moved_subagent")]
        #[test_case::test_case(Case::AutoAllowCoversItsNestedSubagent ; "auto_allow_covers_its_nested_subagent")]
        #[test_case::test_case(Case::AutoAllowLeavesAPluginSession ; "auto_allow_leaves_a_plugin_session")]
        #[test_case::test_case(Case::GoneAutoAllowAllowsNothing ; "gone_auto_allow_allows_nothing")]
        #[test_case::test_case(Case::InteractiveMessageEndsAutoAllow ; "interactive_message_ends_auto_allow")]
        #[test_case::test_case(Case::ModelMessageEndsAutoAllow ; "model_message_ends_auto_allow")]
        #[test_case::test_case(Case::AutoAllowMessageLoosensNothing ; "auto_allow_message_loosens_nothing")]
        #[test_case::test_case(Case::AttendCoversItsBackgroundAsk ; "attend_covers_its_background_ask")]
        #[test_case::test_case(Case::RebindCoversItsBackgroundAsk ; "rebind_covers_its_background_ask")]
        #[test_case::test_case(Case::BackgroundQuestionFollowsItsClient ; "background_question_follows_its_client")]
        #[test_case::test_case(Case::BackgroundQuestionOutlivesAnotherRun ; "background_question_outlives_another_run")]
        #[test_case::test_case(Case::ResultWakesAnIdleSession ; "result_wakes_an_idle_session")]
        #[test_case::test_case(Case::PromptSentFirstTakesTheResultAlong ; "prompt_sent_first_takes_the_result_along")]
        #[test_case::test_case(Case::HoldPutsWakesOff ; "hold_puts_wakes_off")]
        #[test_case::test_case(Case::AskPutsWakesOff ; "ask_puts_wakes_off")]
        #[test_case::test_case(Case::PromptsTypedInAWokenRunJoinIt ; "prompts_typed_in_a_woken_run_join_it")]
        #[test_case::test_case(Case::RequestedCompactionRunsBeforeTheWake ; "requested_compaction_runs_before_the_wake")]
        #[test_case::test_case(Case::CancelStopsAWokenRun ; "cancel_stops_a_woken_run")]
        $(#[$attr])*
        async fn $name($case: Case) $body
    };
}

impl Case {
    /// What the model answers, request by request.
    pub fn script(self) -> Vec<Turn> {
        match self {
            Self::PromptRunEndsWithTotals | Self::KeyActsOnce => vec![Turn::Text(REPLY)],
            Self::CancelQueuedItemThenRun => vec![Turn::Stall(THINKING)],
            Self::PermissionIsForwarded => guarded_then_reply(GUARDED_CALL).into(),
            Self::AutoAllowPersistsNothing => guarded_then_reply(GUARDED_CALL)
                .into_iter()
                .chain(guarded_then_reply(SECOND_GUARDED_CALL))
                .collect(),
            Self::SubagentAskCarriesOrigin => delegate_then_reply(true).into(),
            Self::NestedAskWithoutChannelIsDenied => delegate_then_reply(false).into(),
            Self::EndInputDrainsTheQueue => vec![Turn::Text(REPLY), Turn::Text(REPLY)],
            Self::DetachIsFinal
            | Self::UnknownCommandIsUnsupported
            | Self::DraftKeepsItsWriters
            | Self::PlanFileIsNoGrant
            | Self::SlowSubscriberResumes
            | Self::ProposedIdIsKept
            | Self::StartConfigApplies
            | Self::ModelPolicyIsEnforced
            | Self::UiGoesToItsAudience
            | Self::PluginListsSurviveAReconnect
            | Self::McpServersAreCheckedAtOpen
            | Self::McpToggleNeedsServers => Vec::new(),
            Self::BtwRunsBesideTheSession => vec![Turn::Stall(THINKING), Turn::Text(REPLY)],
            Self::IdsSurviveAReopen
            | Self::ForkCutsWhereAsked
            | Self::ConfigChangesApply
            | Self::TitleIsTheSessions
            | Self::FolderIsTheSessions => vec![Turn::Text(REPLY)],
            Self::CancelToolStopsOneCall => held_then_reply(false).into(),
            Self::CancelToolStopsItsSubagent => outlive_then_reply(Outliving::Task).into(),
            Self::MovedCallFinishes => moved_then_reply(DetachedEnd::Finished).into(),
            Self::MovedCallIsCancelled | Self::MovedCallEndsWithItsSession => {
                moved_then_reply(DetachedEnd::Stopped).into()
            }
            Self::MovedCallIsLost => moved_then(DetachedEnd::Lost, [Turn::Text(REPLY)]),
            Self::MovedCallEndsAsItMoves => moved_then_reply(DetachedEnd::LostAsItMoves).into(),
            Self::CancelSubagentStopsIt
            | Self::ForgottenTaskStaysGone
            | Self::CancelAllCutsTheSubagent
            | Self::SubagentSendReachesIt => held_then_reply(true).into(),
            Self::CancelSubagentStopsAPluginSession => {
                outlive_then_reply(Outliving::PluginSession).into()
            }
            Self::CancelToolStopsANestedSubagent | Self::CancelSubagentStopsANestedSession => {
                outlive_then_reply(Outliving::Nested).into()
            }
            Self::AutoRunNeverAllowsAMovedSubagent
            | Self::AutoRunNeverAllowsAGoneClientsSubagent
            | Self::AutoAllowCoversItsMovedSubagent
            | Self::GoneAutoAllowAllowsNothing
            | Self::InteractiveMessageEndsAutoAllow
            | Self::AutoAllowMessageLoosensNothing
            | Self::AttendCoversItsBackgroundAsk
            | Self::RebindCoversItsBackgroundAsk => outlive_then_stall(Outliving::Task),
            Self::ModelMessageEndsAutoAllow => {
                messaged_then_stall(outlive_then_reply(Outliving::Task))
            }
            Self::BackgroundQuestionFollowsItsClient
            | Self::BackgroundQuestionOutlivesAnotherRun => messaged_then_stall([
                Turn::tool(MOVED_CALL, INQUIRE_TOOL, json!({})),
                Turn::Text(REPLY),
            ]),
            Self::AutoRunNeverAllowsANestedSubagent | Self::AutoAllowCoversItsNestedSubagent => {
                outlive_then_stall(Outliving::Nested)
            }
            Self::AutoRunNeverAllowsAPluginSession | Self::AutoAllowLeavesAPluginSession => {
                outlive_then_stall(Outliving::PluginSession)
            }
            Self::ResultWakesAnIdleSession | Self::HoldPutsWakesOff => {
                moved_then(DetachedEnd::Finished, [Turn::Text(REPLY)])
            }
            Self::AskPutsWakesOff => vec![
                Turn::tool(
                    MOVED_CALL,
                    OUTLIVE_TOOL,
                    json!({ UNDER_FIELD: Outliving::Task }),
                ),
                Turn::tool(MESSAGE_CALL, MESSAGE_TOOL, json!({})),
                Turn::tool(OTHER_MOVED_CALL, DETACHED_TOOL, json!({})),
                Turn::Text(REPLY),
                Turn::Text(REPLY),
            ],
            Self::PromptSentFirstTakesTheResultAlong => {
                let replies = [Turn::Text(REPLY), Turn::Text(REPLY)];
                moved_then(DetachedEnd::Finished, replies)
            }
            Self::PromptsTypedInAWokenRunJoinIt => {
                moved_then(DetachedEnd::Finished, held_then_reply(false))
            }
            Self::RequestedCompactionRunsBeforeTheWake => {
                let replies = [Turn::Text(SUMMARY), Turn::Text(REPLY)];
                moved_then(DetachedEnd::FinishedAndCompacts, replies)
            }
            Self::CancelStopsAWokenRun => {
                let replies = [Turn::Stall(THINKING), Turn::Text(REPLY)];
                moved_then(DetachedEnd::Finished, replies)
            }
            Self::QueuedPromptSteersTheRun
            | Self::SteerJoinsTheRun
            | Self::RemoveNeverCutsTheRun => held_then_reply(false).into(),
            Self::QueuedPromptsShareOneRun => vec![Turn::Stall(THINKING), Turn::Text(REPLY)],
            Self::LiveOutputStreamsWhileQuiet => vec![
                Turn::tool(LIVE_CALL, LIVE_TOOL, json!({})),
                Turn::Text(REPLY),
            ],
            Self::RetryAndCancelKeepTheTranscript => vec![
                Turn::Flake(PARTIAL),
                Turn::Text(REPLY),
                Turn::Stall(THINKING),
            ],
            Self::DeclinedReplyIsTakenBack => vec![Turn::Decline(PARTIAL)],
            Self::ResumeRunsWhereTheClientIs => vec![Turn::Text(REPLY), Turn::Text(REPLY)],
            Self::SlashCommandsExpandOnTheHost => vec![Turn::Text(REPLY), Turn::Text(SUMMARY)],
            Self::EveryItemEndsOnce | Self::QueueMoveNamesItsPlace => vec![Turn::Stall(THINKING)],
            Self::SeveralSubscribersShareOneLog => vec![Turn::Text(REPLY)],
            Self::AnswerRaceFirstWins
            | Self::UnattendedAskWaits
            | Self::UnrenderedAskWaits
            | Self::UnattendedAskDeniedAfter
            | Self::DroppedStreamRebinds
            | Self::ResumeFromEverySeq
            | Self::AttendReroutesAPendingAsk
            | Self::RebindAppliesItsAttendance => guarded_then_reply(GUARDED_CALL).into(),
            Self::AutoAllowAnswersOnlyItsOwnRuns => guarded_then_reply(GUARDED_CALL)
                .into_iter()
                .chain(guarded_then_reply(SECOND_GUARDED_CALL))
                .collect(),
        }
    }

    /// How the host the case runs on treats its subscribers.
    pub fn settings(self) -> HostSettings {
        match self {
            Self::UnattendedAskDeniedAfter | Self::AskPutsWakesOff => HostSettings {
                unattended_asks: UnattendedAsks::DenyAfter(DENY_AFTER),
                ..HostSettings::default()
            },
            Self::SlowSubscriberResumes => HostSettings {
                feed_capacity: SLOW_FEED_CAPACITY,
                ..HostSettings::default()
            },
            _ => HostSettings::default(),
        }
    }

    /// `cwd` is where the host opens the case's session, an empty folder the
    /// case may write to. The host's model policy refuses [`EXCLUDED_MODEL`].
    pub async fn run(self, api: &dyn SessionApi, cwd: &Path) {
        match self {
            Self::PromptRunEndsWithTotals => prompt_run_ends_with_totals(api, cwd).await,
            Self::KeyActsOnce => key_acts_once(api, cwd).await,
            Self::CancelQueuedItemThenRun => cancel_queued_item_then_run(api, cwd).await,
            Self::PermissionIsForwarded => permission_is_forwarded(api, cwd).await,
            Self::AutoAllowPersistsNothing => auto_allow_persists_nothing(api, cwd).await,
            Self::SubagentAskCarriesOrigin => subagent_ask_carries_origin(api, cwd).await,
            Self::NestedAskWithoutChannelIsDenied => {
                nested_ask_without_channel_is_denied(api, cwd).await;
            }
            Self::EndInputDrainsTheQueue => end_input_drains_the_queue(api, cwd).await,
            Self::DetachIsFinal => detach_is_final(api, cwd).await,
            Self::UnknownCommandIsUnsupported => unknown_command_is_unsupported(api, cwd).await,
            Self::DraftKeepsItsWriters => draft_keeps_its_writers(api, cwd).await,
            Self::TitleIsTheSessions => title_is_the_sessions(api, cwd).await,
            Self::FolderIsTheSessions => folder_is_the_sessions(api, cwd).await,
            Self::PlanFileIsNoGrant => plan_file_is_no_grant(api, cwd).await,
            Self::ForgottenTaskStaysGone => forgotten_task_stays_gone(api, cwd).await,
            Self::SeveralSubscribersShareOneLog => {
                several_subscribers_share_one_log(api, cwd).await;
            }
            Self::AnswerRaceFirstWins => answer_race_first_wins(api, cwd).await,
            Self::AutoAllowAnswersOnlyItsOwnRuns => {
                auto_allow_answers_only_its_own_runs(api, cwd).await;
            }
            Self::UnattendedAskWaits => {
                let unattended = subscriber(Attendance::Unattended, permissions());
                unattended_ask_waits(api, cwd, unattended).await;
            }
            Self::UnrenderedAskWaits => {
                let renders_nothing = subscriber(Attendance::Interactive, AskKinds::default());
                unattended_ask_waits(api, cwd, renders_nothing).await;
            }
            Self::UnattendedAskDeniedAfter => unattended_ask_denied_after(api, cwd).await,
            Self::DroppedStreamRebinds => dropped_stream_rebinds(api, cwd).await,
            Self::ResumeFromEverySeq => resume_from_every_seq(api, cwd).await,
            Self::SlowSubscriberResumes => slow_subscriber_resumes(api, cwd).await,
            Self::ProposedIdIsKept => proposed_id_is_kept(api, cwd).await,
            Self::StartConfigApplies => start_config_applies(api, cwd).await,
            Self::ResumeRunsWhereTheClientIs => resume_runs_where_the_client_is(api, cwd).await,
            Self::ModelPolicyIsEnforced => model_policy_is_enforced(api, cwd).await,
            Self::SlashCommandsExpandOnTheHost => {
                slash_commands_expand_on_the_host(api, cwd).await;
            }
            Self::EveryItemEndsOnce => every_item_ends_once(api, cwd).await,
            Self::QueueMoveNamesItsPlace => queue_move_names_its_place(api, cwd).await,
            Self::UiGoesToItsAudience => ui_goes_to_its_audience(api, cwd).await,
            Self::PluginListsSurviveAReconnect => {
                plugin_lists_survive_a_reconnect(api, cwd).await;
            }
            Self::AttendReroutesAPendingAsk => attend_reroutes_a_pending_ask(api, cwd).await,
            Self::RebindAppliesItsAttendance => rebind_applies_its_attendance(api, cwd).await,
            Self::IdsSurviveAReopen => ids_survive_a_reopen(api, cwd).await,
            Self::ForkCutsWhereAsked => fork_cuts_where_asked(api, cwd).await,
            Self::CancelToolStopsOneCall => cancel_tool_stops_one_call(api, cwd).await,
            Self::CancelToolStopsItsSubagent | Self::CancelToolStopsANestedSubagent => {
                cancel_tool_stops_the_subagent_under_it(api, cwd).await;
            }
            Self::CancelAllCutsTheSubagent => cancel_all_cuts_the_subagent(api, cwd).await,
            Self::CancelSubagentStopsIt => cancel_subagent_stops_it(api, cwd).await,
            Self::SubagentSendReachesIt => subagent_send_reaches_it(api, cwd).await,
            Self::McpServersAreCheckedAtOpen => mcp_servers_are_checked_at_open(api, cwd).await,
            Self::QueuedPromptSteersTheRun => queued_prompt_steers_the_run(api, cwd).await,
            Self::QueuedPromptsShareOneRun => queued_prompts_share_one_run(api, cwd).await,
            Self::SteerJoinsTheRun => steer_joins_the_run(api, cwd).await,
            Self::RemoveNeverCutsTheRun => remove_never_cuts_the_run(api, cwd).await,
            Self::LiveOutputStreamsWhileQuiet => live_output_streams_while_quiet(api, cwd).await,
            Self::RetryAndCancelKeepTheTranscript => {
                retry_and_cancel_keep_the_transcript(api, cwd).await;
            }
            Self::DeclinedReplyIsTakenBack => {
                declined_reply_is_taken_back(api, cwd).await;
            }
            Self::ConfigChangesApply => config_changes_apply(api, cwd).await,
            Self::BtwRunsBesideTheSession => btw_runs_beside_the_session(api, cwd).await,
            Self::McpToggleNeedsServers => mcp_toggle_needs_servers(api, cwd).await,
            Self::MovedCallFinishes => {
                moved_call_ends_on_its_own(api, cwd, ToolStatus::Done, DETACHED_RAN).await;
            }
            Self::MovedCallIsCancelled => moved_call_is_cancelled(api, cwd).await,
            Self::MovedCallIsLost => moved_call_is_lost(api, cwd).await,
            Self::MovedCallEndsAsItMoves => {
                moved_call_ends_on_its_own(api, cwd, ToolStatus::Error, DETACHED_RECEIPT).await;
            }
            Self::MovedCallEndsWithItsSession => {
                moved_call_ends_with_its_session(api, cwd).await;
            }
            Self::CancelSubagentStopsAPluginSession => {
                cancel_stops_an_outliving_subagent(api, cwd, false).await;
            }
            Self::CancelSubagentStopsANestedSession => {
                cancel_stops_an_outliving_subagent(api, cwd, true).await;
            }
            Self::AutoRunNeverAllowsAMovedSubagent
            | Self::AutoRunNeverAllowsANestedSubagent
            | Self::AutoRunNeverAllowsAPluginSession => {
                let opener = Attendance::Interactive;
                outliving_work_asks(api, cwd, opener, Messenger::Opener, false).await;
            }
            Self::AutoRunNeverAllowsAGoneClientsSubagent => {
                let opener = Attendance::Interactive;
                outliving_work_asks(api, cwd, opener, Messenger::OtherAlone, false).await;
            }
            Self::AutoAllowMessageLoosensNothing => {
                let opener = Attendance::Interactive;
                outliving_work_asks(api, cwd, opener, Messenger::Other, false).await;
            }
            Self::AutoAllowCoversItsMovedSubagent | Self::AutoAllowCoversItsNestedSubagent => {
                let opener = Attendance::AutoAllow;
                outliving_work_asks(api, cwd, opener, Messenger::Opener, true).await;
            }
            Self::AutoAllowLeavesAPluginSession => {
                let opener = Attendance::AutoAllow;
                outliving_work_asks(api, cwd, opener, Messenger::Opener, false).await;
            }
            Self::GoneAutoAllowAllowsNothing => {
                let opener = Attendance::AutoAllow;
                outliving_work_asks(api, cwd, opener, Messenger::OtherAlone, false).await;
            }
            Self::InteractiveMessageEndsAutoAllow => {
                let opener = Attendance::AutoAllow;
                outliving_work_asks(api, cwd, opener, Messenger::Other, false).await;
            }
            Self::ModelMessageEndsAutoAllow => {
                let opener = Attendance::AutoAllow;
                outliving_work_asks(api, cwd, opener, Messenger::OthersModel, false).await;
            }
            Self::AttendCoversItsBackgroundAsk => {
                switch_covers_a_background_ask(api, cwd, false).await;
            }
            Self::RebindCoversItsBackgroundAsk => {
                switch_covers_a_background_ask(api, cwd, true).await;
            }
            Self::BackgroundQuestionFollowsItsClient => {
                background_question_follows_its_client(api, cwd).await;
            }
            Self::BackgroundQuestionOutlivesAnotherRun => {
                background_question_outlives_another_run(api, cwd).await;
            }
            Self::ResultWakesAnIdleSession => result_wakes_an_idle_session(api, cwd).await,
            Self::PromptSentFirstTakesTheResultAlong => {
                prompt_sent_first_takes_the_result_along(api, cwd).await;
            }
            Self::HoldPutsWakesOff => hold_puts_wakes_off(api, cwd).await,
            Self::AskPutsWakesOff => ask_puts_wakes_off(api, cwd).await,
            Self::PromptsTypedInAWokenRunJoinIt => {
                prompts_typed_in_a_woken_run_join_it(api, cwd).await;
            }
            Self::RequestedCompactionRunsBeforeTheWake => {
                requested_compaction_runs_before_the_wake(api, cwd).await;
            }
            Self::CancelStopsAWokenRun => cancel_stops_a_woken_run(api, cwd).await,
        }
    }
}

/// A call of the suite's tool that meets the permission prompt.
pub fn guarded_call(call: &'static str) -> Turn {
    Turn::tool(call, GUARDED_TOOL, json!({ TARGET_FIELD: TARGET }))
}

/// A call of the suite's live tool that writes `lines` chatty lines to its
/// buffer, a hundred a second, then works until it is stopped.
pub fn chatty_call(call: &'static str, lines: usize) -> Turn {
    Turn::tool(call, LIVE_TOOL, json!({ LINES_FIELD: lines }))
}

fn guarded_then_reply(call: &'static str) -> [Turn; 2] {
    [guarded_call(call), Turn::Text(REPLY)]
}

fn held_then_reply(subagent: bool) -> [Turn; 2] {
    [
        Turn::tool(HELD_CALL, HOLD_TOOL, json!({ SUBAGENT_FIELD: subagent })),
        Turn::Text(REPLY),
    ]
}

fn moved_then_reply(end: DetachedEnd) -> [Turn; 2] {
    [
        Turn::tool(MOVED_CALL, DETACHED_TOOL, json!({ END_FIELD: end })),
        Turn::Text(REPLY),
    ]
}

fn moved_then(end: DetachedEnd, more: impl IntoIterator<Item = Turn>) -> Vec<Turn> {
    moved_then_reply(end).into_iter().chain(more).collect()
}

fn outlive_then_reply(under: Outliving) -> [Turn; 2] {
    [
        Turn::tool(MOVED_CALL, OUTLIVE_TOOL, json!({ UNDER_FIELD: under })),
        Turn::Text(REPLY),
    ]
}

/// The second run stays open while the first one's work asks.
fn outlive_then_stall(under: Outliving) -> Vec<Turn> {
    outlive_then_reply(under)
        .into_iter()
        .chain([Turn::Stall(THINKING)])
        .collect()
}

/// The model of the second run messages the work `first` left behind, and
/// that run stays open while the work asks.
fn messaged_then_stall(first: [Turn; 2]) -> Vec<Turn> {
    first
        .into_iter()
        .chain([
            Turn::tool(MESSAGE_CALL, MESSAGE_TOOL, json!({})),
            Turn::Stall(THINKING),
        ])
        .collect()
}

fn delegate_then_reply(answerable: bool) -> [Turn; 2] {
    [
        Turn::tool(
            DELEGATE_CALL,
            DELEGATE_TOOL,
            json!({ ANSWERABLE_FIELD: answerable }),
        ),
        Turn::Text(REPLY),
    ]
}

/// One client's subscription. It folds everything it reads, so a client
/// that resumes carries its view over.
pub struct Watch {
    pub id: SubscriptionId,
    pub epoch: LogEpoch,
    events: EventStream,
    /// What the client folded so far, across the subscriptions it resumed.
    pub view: SessionView,
    /// This subscription's catch-up, `ReplayComplete` last.
    caught_up: Vec<Sequenced>,
    /// The live events read after it.
    pub seen: Vec<Sequenced>,
}

impl Watch {
    pub async fn attach(api: &dyn SessionApi, session: &SessionId, subscriber: Subscriber) -> Self {
        let request = subscribe_request(session, subscriber, None, None);
        Self::subscribe(api, request, SessionView::default()).await
    }

    /// `view` is what the client folded before this subscription.
    async fn subscribe(
        api: &dyn SessionApi,
        request: SubscribeRequest,
        mut view: SessionView,
    ) -> Self {
        let Subscription {
            id,
            epoch,
            mut events,
        } = api.subscribe(request).await.expect(SUBSCRIBE_FAILED);
        let mut caught_up = Vec::new();
        while let Some(event) = events.next().await {
            view.apply(&event);
            let complete = matches!(event.event, SessionEvent::ReplayComplete);
            caught_up.push(event);
            if complete {
                break;
            }
        }
        Self {
            id,
            epoch,
            events,
            view,
            caught_up,
            seen: Vec::new(),
        }
    }

    /// The seq the catch-up folded up to.
    pub fn replayed_at(&self) -> Seq {
        self.caught_up.last().expect(NO_CATCH_UP).seq
    }

    fn resume_point(&self) -> ResumePoint {
        let last = self
            .seen
            .last()
            .or(self.caught_up.last())
            .expect(NO_CATCH_UP);
        ResumePoint {
            epoch: self.epoch.clone(),
            seq: last.seq,
        }
    }

    /// The fold of what this subscription read up to `seq`, for a client
    /// that never resumed.
    fn view_at(&self, seq: Seq) -> SessionView {
        let mut view = SessionView::default();
        for event in self.caught_up.iter().chain(&self.seen) {
            if event.seq <= seq {
                view.apply(event);
            }
        }
        view
    }

    /// Drops the stream, as a lost connection does, and keeps what the
    /// client needs to come back.
    fn drop_stream(self) -> (SubscriptionId, ResumePoint, SessionView) {
        let resume = self.resume_point();
        (self.id, resume, self.view)
    }

    pub async fn find<T>(&mut self, pick: impl Fn(&Sequenced) -> Option<T>) -> T {
        loop {
            let event = self.events.next().await.expect(STREAM_ENDED);
            if let Some(picked) = pick(self.fold(event)) {
                return picked;
            }
        }
    }

    async fn drafted(&mut self) {
        self.find(|event| matches!(event.event, SessionEvent::Draft { .. }).then_some(()))
            .await;
    }

    /// What the stream already holds, read without waiting.
    pub fn ready(&mut self) -> &[Sequenced] {
        let from = self.seen.len();
        while let Some(Some(event)) = unconstrained(self.events.next()).now_or_never() {
            self.fold(event);
        }
        &self.seen[from..]
    }

    /// A `Ui` delivery is never logged and shares the `seq` of the logged
    /// event before it.
    fn fold(&mut self, event: Sequenced) -> &Sequenced {
        if let Some(last) = self.seen.last() {
            let delivered = matches!(event.event, SessionEvent::Ui { .. });
            assert!(
                event.seq > last.seq || (delivered && event.seq == last.seq),
                "{SEQ_NOT_INCREASING}: {event:?}"
            );
        }
        self.view.apply(&event);
        self.seen.push(event);
        &self.seen[self.seen.len() - 1]
    }

    pub async fn read_to(&mut self, seq: Seq) {
        if self.resume_point().seq < seq {
            self.find(|event| (event.seq >= seq).then_some(())).await;
        }
    }

    /// The root run that ends next.
    pub async fn run_ended(&mut self) -> (RunOutcome, SessionTotals) {
        self.find(|event| match &event.event {
            SessionEvent::RunEnded { outcome, spent, .. } if event.origin.is_none() => {
                Some((outcome.clone(), spent.clone()))
            }
            _ => None,
        })
        .await
    }

    /// The next permission ask, before its run ends.
    async fn ask(&mut self) -> (Sequenced, AskId, Box<PermissionAsk>) {
        self.find(|event| match &event.event {
            SessionEvent::Ask {
                id,
                ask: Ask::Permission(permission),
            } => Some(Some((event.clone(), id.clone(), permission.clone()))),
            SessionEvent::RunEnded { .. } if event.origin.is_none() => Some(None),
            _ => None,
        })
        .await
        .expect(NOT_ASKED)
    }

    /// Who answered `id`, once it is resolved.
    async fn resolved(&mut self, id: &AskId) -> (AskResolver, Option<SubscriptionId>) {
        self.find(|event| match &event.event {
            SessionEvent::AskResolved {
                id: resolved,
                resolver,
            } if resolved == id => Some((resolver.clone(), event.by.clone())),
            _ => None,
        })
        .await
    }

    /// The next plugin UI delivered to this stream.
    async fn ui(&mut self) -> UiRequest {
        self.find(|event| match &event.event {
            SessionEvent::Ui { request } => Some(request.clone()),
            _ => None,
        })
        .await
    }

    /// Whether this subscription read anything but its own catch-up again.
    fn replayed(&self) -> bool {
        self.seen
            .iter()
            .any(|event| matches!(event.event, SessionEvent::ReplayComplete))
    }

    /// Reads to the end of the stream.
    async fn rest(&mut self) -> &[Sequenced] {
        while let Some(event) = self.events.next().await {
            self.view.apply(&event);
            self.seen.push(event);
        }
        &self.seen
    }

    fn asks(&self) -> usize {
        self.seen
            .iter()
            .filter(|event| matches!(event.event, SessionEvent::Ask { .. }))
            .count()
    }

    fn asked(&self) -> bool {
        self.asks() > 0
    }

    /// The asks the catch-up raised.
    fn pending(&self) -> Vec<AskId> {
        self.caught_up
            .iter()
            .filter_map(|event| match &event.event {
                SessionEvent::Ask { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    fn runs_started(&self) -> usize {
        self.seen
            .iter()
            .filter(|event| event.origin.is_none())
            .filter(|event| matches!(event.event, SessionEvent::RunStarted { .. }))
            .count()
    }

    /// The root call's last reported state.
    fn call(&self, id: &str) -> &ToolCall {
        self.seen
            .iter()
            .rev()
            .filter(|event| event.origin.is_none())
            .find_map(|event| match &event.event {
                SessionEvent::ToolCall { call } if call.id.0 == id => Some(call),
                _ => None,
            })
            .expect(NO_SUCH_CALL)
    }
}

fn policy() -> Policy {
    Policy {
        background: BackgroundMode::Blocking,
        questions: QuestionMode::Excluded,
        tools: ExcludedTools::default(),
    }
}

fn permissions() -> AskKinds {
    AskKinds {
        permission: true,
        ..AskKinds::default()
    }
}

fn questions() -> AskKinds {
    AskKinds {
        question: true,
        ..permissions()
    }
}

fn subscriber(attendance: Attendance, asks: AskKinds) -> Subscriber {
    Subscriber {
        attendance,
        asks,
        ui: UiSupport::default(),
        client: ClientInfo {
            name: CLIENT.into(),
            version: CLIENT.into(),
            kind: ClientKind::Tui,
        },
    }
}

fn interactive() -> Subscriber {
    subscriber(Attendance::Interactive, permissions())
}

fn subscribe_request(
    session: &SessionId,
    subscriber: Subscriber,
    resume: Option<ResumePoint>,
    rebind: Option<SubscriptionId>,
) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber,
        resume,
        rebind,
    }
}

async fn open(api: &dyn SessionApi, cwd: &Path) -> SessionId {
    opened(api, cwd).await.id
}

async fn opened(api: &dyn SessionApi, cwd: &Path) -> SessionInfo {
    api.open(new_session(cwd, None, StartConfig::default()))
        .await
        .expect(OPEN_FAILED)
}

fn new_session(cwd: &Path, id: Option<SessionId>, config: StartConfig) -> OpenSession {
    OpenSession::New {
        id,
        cwd: cwd.to_path_buf(),
        policy: policy(),
        config,
        mcp_servers: Vec::new(),
    }
}

fn key(key: &str) -> CommandKey {
    CommandKey(key.into())
}

fn prompt() -> Command {
    prompt_text(PROMPT)
}

fn prompt_text(text: &str) -> Command {
    Command::Prompt {
        input: PromptInput {
            text: text.into(),
            images: Vec::new(),
        },
    }
}

fn set_draft(text: String, writers: Option<DraftWriters>) -> Command {
    Command::SetDraft { text, writers }
}

fn queued(key: &str) -> CommandAck {
    CommandAck::Queued {
        item: QueueItemId(key.into()),
    }
}

fn press(key: &str) -> Command {
    Command::Ui {
        event: UiEvent::Key {
            win: WINDOW,
            key: key.into(),
        },
    }
}

fn flash(text: &str) -> UiRequest {
    UiRequest::Flash { text: text.into() }
}

fn attend(attendance: Attendance) -> Command {
    Command::Attend {
        attendance,
        asks: permissions(),
    }
}

fn answer(ask: &AskId, answer: PermissionAnswer) -> Command {
    Command::Answer {
        ask: ask.clone(),
        answer: AskAnswer::Permission { answer },
    }
}

fn ended_with(events: &[Sequenced], reason: &EndReason, totals: &SessionTotals) -> bool {
    matches!(
        events.last().map(|last| &last.event),
        Some(SessionEvent::SessionEnded { reason: ended, totals: spent, .. })
            if ended == reason && spent == totals
    )
}

async fn prompt_run_ends_with_totals(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    let ack = api.send(&watch.id, key(FIRST), prompt()).await;
    assert_eq!(ack, Ok(queued(FIRST)));
    let queue_by = watch
        .find(|event| match &event.event {
            SessionEvent::Queue { items } if !items.is_empty() => Some(event.by.clone()),
            _ => None,
        })
        .await;
    assert_eq!(queue_by, Some(watch.id.clone()));
    let (cause, run_by) = watch
        .find(|event| match &event.event {
            SessionEvent::RunStarted { cause, .. } => Some((cause.clone(), event.by.clone())),
            _ => None,
        })
        .await;
    assert_eq!(
        cause,
        RunCause::Prompt {
            items: vec![QueueItemId(FIRST.into())]
        }
    );
    assert_eq!(run_by, Some(watch.id.clone()));
    let (outcome, spent) = watch.run_ended().await;
    assert!(
        matches!(
            outcome,
            RunOutcome::Done {
                reason: DoneReason::EndTurn,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_ne!(spent, SessionTotals::default());

    let totals = api.close(session).await.expect(CLOSE_FAILED);
    assert!(ended_with(watch.rest().await, &EndReason::Closed, &totals));
}

/// A resend gets the first ack and acts no more. The same key with another
/// command is refused.
async fn key_acts_once(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    let first = api.send(&watch.id, key(FIRST), prompt()).await;
    let again = api.send(&watch.id, key(FIRST), prompt()).await;
    let draft = set_draft(DRAFT.into(), None);
    let reused = api.send(&watch.id, key(FIRST), draft).await;
    assert_eq!(first, Ok(queued(FIRST)));
    assert_eq!(again, first);
    assert!(
        matches!(
            reused,
            Err(ApiError::Rejected {
                code: RejectCode::KeyReused,
                ..
            })
        ),
        "{reused:?}"
    );
    watch.run_ended().await;

    api.close(session).await.expect(CLOSE_FAILED);
    watch.rest().await;
    assert_eq!(watch.runs_started(), 1);
}

/// An item cancelled while queued never runs, and a cancel names its run.
async fn cancel_queued_item_then_run(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let run: RunId = watch
        .find(|event| match &event.event {
            SessionEvent::RunStarted { run, .. } if event.origin.is_none() => Some(run.clone()),
            _ => None,
        })
        .await;
    watch
        .find(|event| matches!(event.event, SessionEvent::MessageChunk { .. }).then_some(()))
        .await;

    let queued_second = api.send(&watch.id, key(SECOND), prompt()).await;
    assert_eq!(queued_second, Ok(queued(SECOND)));
    let cancel_item = Command::Cancel {
        target: CancelTarget::Item {
            item: QueueItemId(SECOND.into()),
        },
    };
    api.send(&watch.id, key(THIRD), cancel_item)
        .await
        .expect(SEND_FAILED);
    let dropped = watch
        .find(|event| match &event.event {
            SessionEvent::ItemDropped { item, reason } => Some((item.clone(), reason.clone())),
            _ => None,
        })
        .await;
    assert_eq!(dropped, (QueueItemId(SECOND.into()), DropReason::Cancelled));

    let cancel_run = Command::Cancel {
        target: CancelTarget::Run { run },
    };
    api.send(&watch.id, key(FOURTH), cancel_run)
        .await
        .expect(SEND_FAILED);
    let (outcome, _) = watch.run_ended().await;
    assert!(
        matches!(
            outcome,
            RunOutcome::Done {
                reason: DoneReason::Cancelled,
                ..
            }
        ),
        "{outcome:?}"
    );

    api.close(session).await.expect(CLOSE_FAILED);
    watch.rest().await;
    assert_eq!(watch.runs_started(), 1);
}

async fn permission_is_forwarded(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (asked, id, permission) = watch.ask().await;
    assert_eq!(asked.origin, None);
    assert_eq!(permission.tool, GUARDED_TOOL);
    assert_eq!(permission.tool_call.0, GUARDED_CALL);
    assert_eq!(permission.raw_input, json!({ TARGET_FIELD: TARGET }));

    let allow = answer(&id, PermissionAnswer::AllowOnce);
    api.send(&watch.id, key(SECOND), allow.clone())
        .await
        .expect(SEND_FAILED);
    let resolved_by = watch
        .find(|event| match &event.event {
            SessionEvent::AskResolved {
                id: resolved,
                resolver: AskResolver::Answered,
            } if *resolved == id => Some(event.by.clone()),
            _ => None,
        })
        .await;
    assert_eq!(resolved_by, Some(watch.id.clone()));
    watch.run_ended().await;
    let guarded = watch.call(GUARDED_CALL);
    assert_eq!(guarded.status, ToolStatus::Done);
    let output = guarded.output.as_ref().expect(NO_SUCH_CALL);
    assert!(output.text.contains(GUARDED_RAN), "{output:?}");

    let late = api.send(&watch.id, key(THIRD), allow).await;
    assert!(
        matches!(
            late,
            Err(ApiError::Rejected {
                code: RejectCode::AlreadyResolved,
                ..
            })
        ),
        "{late:?}"
    );
    api.close(session).await.expect(CLOSE_FAILED);
}

/// An allow on the subscriber's behalf saves no rule, so the same call asks
/// again once someone is there to answer.
async fn auto_allow_persists_nothing(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut auto = Watch::attach(
        api,
        &session,
        subscriber(Attendance::AutoAllow, permissions()),
    )
    .await;
    api.send(&auto.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    auto.run_ended().await;
    assert!(!auto.asked());
    assert_eq!(auto.call(GUARDED_CALL).status, ToolStatus::Done);
    api.detach(&auto.id).await.expect(DETACH_FAILED);

    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(SECOND), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, permission) = watch.ask().await;
    assert_eq!(permission.tool_call.0, SECOND_GUARDED_CALL);
    api.send(&watch.id, key(THIRD), answer(&id, PermissionAnswer::Deny))
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;

    api.close(session).await.expect(CLOSE_FAILED);
}

/// The ask goes to the root's subscriber, names its subagent, and the
/// answer reaches the subagent's own channel.
async fn subagent_ask_carries_origin(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let origin: Origin = watch
        .find(|event| match &event.event {
            SessionEvent::Subagent { origin, .. } => Some(origin.clone()),
            _ => None,
        })
        .await;
    assert_eq!(origin.parent_tool_call.0, DELEGATE_CALL);
    let (asked, id, permission) = watch.ask().await;
    assert_eq!(asked.origin.as_ref(), Some(&origin));
    let pending = watch.view.asks.iter().find(|pending| pending.id == id);
    assert_eq!(
        pending.and_then(|pending| pending.origin.as_ref()),
        Some(&origin)
    );
    assert_eq!(permission.tool_call.0, SUBAGENT_CALL);

    api.send(
        &watch.id,
        key(SECOND),
        answer(&id, PermissionAnswer::AllowOnce),
    )
    .await
    .expect(SEND_FAILED);
    watch.run_ended().await;
    let output = watch
        .call(DELEGATE_CALL)
        .output
        .as_ref()
        .expect(NO_SUCH_CALL);
    assert!(
        output.text.contains(&AgentAnswer::AllowOnce.encode()),
        "{output:?}"
    );

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A session nested in a subagent denies its own asks, so one that reaches
/// the host is never parked waiting for an answer that cannot arrive.
async fn nested_ask_without_channel_is_denied(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;
    assert!(!watch.asked());
    let output = watch
        .call(DELEGATE_CALL)
        .output
        .as_ref()
        .expect(NO_SUCH_CALL);
    assert!(output.text.contains(NO_ANSWER), "{output:?}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Like `-p`: everything queued runs, then the session ends by itself. The
/// second prompt runs in a run of its own, or joins the first one's if it
/// queued before that run's turn ended.
async fn end_input_drains_the_queue(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let unattended = subscriber(Attendance::Unattended, AskKinds::default());
    let mut watch = Watch::attach(api, &session, unattended).await;

    for item in [FIRST, SECOND] {
        let ack = api.send(&watch.id, key(item), prompt()).await;
        assert_eq!(ack, Ok(queued(item)));
    }
    let ended = api.send(&watch.id, key(THIRD), Command::EndInput).await;
    assert_eq!(ended, Ok(CommandAck::Accepted));

    let events = watch.rest().await;
    let ran = HashMap::from([
        (QueueItemId(FIRST.into()), vec![None]),
        (QueueItemId(SECOND.into()), vec![None]),
    ]);
    assert_eq!(terminal_facts(events), ran, "{NOT_ONE_END}");
    assert!(matches!(
        events.last().map(|last| &last.event),
        Some(SessionEvent::SessionEnded {
            reason: EndReason::Completed,
            totals,
            ..
        }) if *totals != SessionTotals::default()
    ));
}

/// The stream ends with no `SessionEnded`, and the id is gone for good.
async fn detach_is_final(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;

    api.detach(&watch.id).await.expect(DETACH_FAILED);
    let events = watch.rest().await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.event, SessionEvent::SessionEnded { .. }))
    );
    let not_subscribed = ApiError::NotSubscribed {
        subscription: watch.id.clone(),
    };
    assert_eq!(
        api.send(&watch.id, key(FIRST), prompt()).await,
        Err(not_subscribed.clone())
    );
    assert_eq!(api.detach(&watch.id).await, Err(not_subscribed));

    let again = api
        .subscribe(subscribe_request(
            &session,
            interactive(),
            None,
            Some(watch.id.clone()),
        ))
        .await
        .expect(SUBSCRIBE_FAILED);
    assert_ne!(again.id, watch.id);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A command this build cannot name is refused under its wire name, and one
/// whose feature the host does not advertise under that feature's key. An open
/// in a background mode the host lacks is refused the same way.
async fn unknown_command_is_unsupported(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    let watch = Watch::attach(api, &info.id, interactive()).await;

    let future = Command::Unknown(json!({ TYPE_FIELD: FUTURE_COMMAND }));
    let refused = api.send(&watch.id, key(FIRST), future).await;
    assert_eq!(refused, Err(unsupported(FUTURE_COMMAND)));
    let shell = Command::Shell {
        command: SHELL_COMMAND.into(),
        hide_from_model: false,
    };
    let cancel_shell = Command::Cancel {
        target: CancelTarget::Shell {
            id: ShellId(UNKNOWN_CALL.into()),
        },
    };
    let remove_rule = Command::RemovePermissionRule {
        rule: Box::new(PermissionRule {
            layer: RuleLayer::Global,
            tool: SHELL_COMMAND.into(),
            scope: None,
            effect: RuleEffect::Deny,
        }),
    };
    let set_title = Command::SetTitle {
        title: PROMPT.into(),
    };
    let set_cwd = Command::SetCwd {
        cwd: cwd.to_path_buf(),
    };
    let set_plan_file = Command::SetPlanFile {
        path: None,
        shown: false,
    };
    let forget = Command::TaskForget {
        call: ToolCallId(UNKNOWN_CALL.into()),
        part: None,
    };
    let commands = [
        (feature::SHELL, shell),
        (feature::SET_TITLE, set_title),
        (feature::SET_CWD, set_cwd),
        (feature::SET_PLAN_FILE, set_plan_file),
        (feature::TASK_FORGET, forget),
        (feature::HOLD_WAKES, Command::HoldWakes { on: true }),
        (feature::CANCEL_SHELL, cancel_shell),
        (feature::RELOAD, Command::Reload { force: true }),
        (feature::READ_QUOTA, Command::ReadQuota),
        (feature::READ_PERMISSION_RULES, Command::ReadPermissionRules),
        (feature::REMOVE_PERMISSION_RULE, remove_rule),
    ];
    let features = &info.host.features;
    for (feature, command) in commands {
        if !features.contains_key(feature) {
            let refused = api.send(&watch.id, key(feature), command).await;
            assert_eq!(refused, Err(unsupported(feature)));
        }
    }
    if !features.contains_key(feature::BACKGROUND_WAKE) {
        let waking = OpenSession::New {
            id: None,
            cwd: cwd.to_path_buf(),
            policy: Policy {
                background: BackgroundMode::Wake,
                ..policy()
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let refused = api.open(waking).await;
        assert_eq!(refused, Err(unsupported(feature::BACKGROUND_WAKE)));
    }

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// Else a plugin's draft would come back as the user's, to a client that was
/// there and to one that attaches later.
async fn draft_keeps_its_writers(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    let advertised = info.host.features.contains_key(feature::SET_DRAFT_WRITERS);
    assert!(advertised, "{NOT_ADVERTISED}");
    let mut watch = Watch::attach(api, &info.id, interactive()).await;

    let drafts = [
        (FIRST, Some(DraftWriters::Agent)),
        (SECOND, None),
        (THIRD, Some(DraftWriters::Unvouched)),
    ];
    for (nth, writers) in drafts {
        let draft = set_draft(DRAFT.into(), writers.clone());
        api.send(&watch.id, key(nth), draft)
            .await
            .expect(SEND_FAILED);
        watch.drafted().await;
        assert_eq!(watch.view.draft_writers, writers);
    }
    let late = Watch::attach(api, &info.id, interactive()).await;
    assert_eq!(late.view.draft_writers, watch.view.draft_writers);

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// Whether what the session is told next is `event`, as set by `by`.
async fn told_as(watch: &mut Watch, by: &SubscriptionId, event: SessionEvent) {
    let kind = mem::discriminant(&event);
    let told = watch
        .find(|told| (mem::discriminant(&told.event) == kind).then(|| told.clone()))
        .await;
    assert_eq!((told.event, told.by.as_ref()), (event, Some(by)));
}

/// Whoever sets it, every client hears it on one line, a listing has it, and it
/// is there at the next open. The first prompt names no session that has one.
async fn title_is_the_sessions(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    let advertised = info.host.features.contains_key(feature::SET_TITLE);
    assert!(advertised, "{NOT_ADVERTISED}");
    let mut sender = Watch::attach(api, &info.id, interactive()).await;
    let mut other = Watch::attach(api, &info.id, interactive()).await;

    let titled = |title: &str| Command::SetTitle {
        title: title.into(),
    };
    let blank = api.send(&sender.id, key(FIRST), titled(BLANK_TITLE)).await;
    assert!(
        rejected_with(&blank, &RejectCode::InvalidValue),
        "{blank:?}"
    );
    let set = api.send(&sender.id, key(SECOND), titled(RAW_TITLE)).await;
    assert_eq!(set, Ok(CommandAck::Accepted));
    let title = SessionEvent::Title {
        title: TITLE.into(),
    };
    told_as(&mut other, &sender.id, title).await;
    assert_eq!(listed(api, &info.id).await.title.as_deref(), Some(TITLE));

    api.send(&sender.id, key(THIRD), prompt())
        .await
        .expect(SEND_FAILED);
    sender.run_ended().await;
    api.close(info.id.clone()).await.expect(CLOSE_FAILED);
    let info = api.open(resume(&info.id)).await.expect(OPEN_FAILED);
    let back = Watch::attach(api, &info.id, interactive()).await;
    assert_eq!(back.view.title.as_deref(), Some(TITLE), "{NOT_STORED}");

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// On a host whose sessions move. Every client hears of the folder as the host
/// resolved it, a listing goes by it, and the next open runs there.
async fn folder_is_the_sessions(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    if !info.host.features.contains_key(feature::SET_CWD) {
        return api.close(info.id).await.map(drop).expect(CLOSE_FAILED);
    }
    let mut sender = Watch::attach(api, &info.id, interactive()).await;
    let mut other = Watch::attach(api, &info.id, interactive()).await;
    let elsewhere = cwd.join(ELSEWHERE);
    fs::create_dir_all(&elsewhere).expect(WRITE_FAILED);
    let file = cwd.join(TARGET);
    fs::write(&file, DRAFT).expect(WRITE_FAILED);

    let to = |cwd: PathBuf| Command::SetCwd { cwd };
    let no_folders = [
        (FIRST, PathBuf::from(ELSEWHERE)),
        (SECOND, cwd.join(PROMPT)),
        (THIRD, file),
    ];
    for (nth, no_folder) in no_folders {
        let refused = api.send(&sender.id, key(nth), to(no_folder)).await;
        let is_refused = rejected_with(&refused, &RejectCode::InvalidValue);
        assert!(is_refused, "{refused:?}");
    }
    let roundabout = elsewhere.join("..").join(ELSEWHERE);
    let set = api.send(&sender.id, key(FOURTH), to(roundabout)).await;
    assert_eq!(set, Ok(CommandAck::Accepted));
    let elsewhere = fs::canonicalize(elsewhere).expect(WRITE_FAILED);
    let moved = SessionEvent::Cwd {
        cwd: elsewhere.clone(),
    };
    told_as(&mut other, &sender.id, moved).await;
    assert_eq!(listed(api, &info.id).await.cwd, elsewhere);

    api.send(&sender.id, key(FIFTH), prompt())
        .await
        .expect(SEND_FAILED);
    sender.run_ended().await;
    api.close(info.id.clone()).await.expect(CLOSE_FAILED);
    let info = api.open(resume(&info.id)).await.expect(OPEN_FAILED);
    assert_eq!(info.cwd, elsewhere, "{NOT_STORED}");

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// The agent writes the plan file unasked, so none of the three ways a client
/// can name one takes a path outside the folder the host keeps plans in.
async fn plan_file_is_no_grant(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    let advertised = info.host.features.contains_key(feature::SET_PLAN_FILE);
    assert!(advertised, "{NOT_ADVERTISED}");
    let mut sender = Watch::attach(api, &info.id, interactive()).await;
    let mut other = Watch::attach(api, &info.id, interactive()).await;
    let mut sent = 0;
    let mut next = || {
        sent += 1;
        key(&sent.to_string())
    };
    let planning = |path: Option<&Path>| Mode::Plan {
        path: path.map(Path::to_path_buf),
    };
    let switch = |mode: Mode| Command::Config {
        change: ConfigChange::Mode { mode },
    };
    let set = |path: Option<&Path>, shown: bool| Command::SetPlanFile {
        path: path.map(Path::to_path_buf),
        shown,
    };

    api.send(&sender.id, next(), switch(planning(None)))
        .await
        .expect(SEND_FAILED);
    let ours = sender
        .find(|event| match &event.event {
            SessionEvent::Config { config } => match &config.mode {
                Mode::Plan { path } => path.clone(),
                _ => None,
            },
            _ => None,
        })
        .await;
    let plans = ours.parent().expect(NO_PLANS);
    let another = plans.join(TARGET);
    let escape = plans.join("..").join(TARGET);
    let outside = [
        cwd.join(TARGET),
        escape,
        plans.to_path_buf(),
        #[cfg(unix)]
        {
            let link = plans.join(ELSEWHERE);
            symlink(cwd.join(TARGET), &link).expect(WRITE_FAILED);
            link
        },
    ];
    for path in &outside {
        let commands = [set(Some(path), false), switch(planning(Some(path)))];
        for command in commands {
            let refused = api.send(&sender.id, next(), command).await;
            let is_refused = rejected_with(&refused, &RejectCode::InvalidValue);
            assert!(is_refused, "{path:?}: {refused:?}");
        }
        let config = StartConfig {
            mode: Some(planning(Some(path))),
            ..StartConfig::default()
        };
        let refused = api.open(new_session(cwd, None, config)).await;
        let is_refused = rejected_with(&refused, &RejectCode::InvalidValue);
        assert!(is_refused, "{path:?}: {refused:?}");
    }

    for path in [None, Some(&*another)] {
        let refused = api.send(&sender.id, next(), set(path, false)).await;
        let is_refused = rejected_with(&refused, &RejectCode::InvalidValue);
        assert!(is_refused, "{THE_MODE_LEADS}: {refused:?}");
    }
    let mut told = async |command: Command, path: Option<&Path>, shown: bool| {
        let ack = api.send(&sender.id, next(), command).await;
        assert_eq!(ack, Ok(CommandAck::Accepted));
        let path = path.map(Path::to_path_buf);
        told_as(
            &mut other,
            &sender.id,
            SessionEvent::PlanFile {
                path,
                shown,
                content: None,
            },
        )
        .await;
    };
    told(set(Some(&ours), true), Some(&ours), true).await;
    let build = Command::Config {
        change: ConfigChange::Mode { mode: Mode::Build },
    };
    api.send(&sender.id, key(FIRST), build)
        .await
        .expect(SEND_FAILED);
    told(set(None, true), None, false).await;
    let roundabout = plans.join("..").join(plans.file_name().expect(NO_PLANS));
    let roundabout = roundabout.join(TARGET);
    told(set(Some(&roundabout), false), Some(&another), false).await;

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// One that runs is refused. A finished one goes for every client, once, also
/// after a reopen, when only the file knows of it.
async fn forgotten_task_stays_gone(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    let advertised = info.host.features.contains_key(feature::TASK_FORGET);
    assert!(advertised, "{NOT_ADVERTISED}");
    let mut watch = Watch::attach(api, &info.id, interactive()).await;
    let forget = |call: &str| Command::TaskForget {
        call: ToolCallId(call.into()),
        part: None,
    };
    let forgotten = SessionEvent::TaskForgotten {
        call: ToolCallId(HELD_CALL.into()),
        part: None,
    };
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let child = announced_child(&mut watch).await;
    let refused = api.send(&watch.id, key(SECOND), forget(HELD_CALL)).await;
    assert!(
        rejected_with(&refused, &RejectCode::StillRunning),
        "{refused:?}"
    );
    api.send(&watch.id, key(THIRD), stop_subagent(&child))
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;
    api.close(info.id.clone()).await.expect(CLOSE_FAILED);

    let info = api.open(resume(&info.id)).await.expect(OPEN_FAILED);
    let watch = Watch::attach(api, &info.id, interactive()).await;
    let mut other = Watch::attach(api, &info.id, interactive()).await;
    for (nth, call) in [
        (FIRST, UNKNOWN_CALL),
        (SECOND, HELD_CALL),
        (THIRD, HELD_CALL),
    ] {
        let ack = api.send(&watch.id, key(nth), forget(call)).await;
        assert_eq!(ack, Ok(CommandAck::Accepted));
    }
    told_as(&mut other, &watch.id, forgotten.clone()).await;
    api.close(info.id).await.expect(CLOSE_FAILED);
    let told = other.rest().await.iter();
    let told = told.filter(|told| told.event == forgotten).count();
    assert_eq!(told, 1, "{FORGOTTEN_ONCE}");
}

fn unsupported(feature: &str) -> ApiError {
    ApiError::Unsupported {
        feature: feature.into(),
    }
}

fn rejected_with<T>(result: &Result<T, ApiError>, code: &RejectCode) -> bool {
    matches!(result, Err(ApiError::Rejected { code: refused, .. }) if refused == code)
}

async fn listed(api: &dyn SessionApi, session: &SessionId) -> SessionSummary {
    let live = ListFilter {
        cwd: None,
        live_only: true,
    };
    api.list(live)
        .await
        .expect(LIST_FAILED)
        .into_iter()
        .find(|summary| summary.id == *session)
        .expect(NOT_LISTED)
}

async fn needs_input(api: &dyn SessionApi, session: &SessionId) -> bool {
    listed(api, session).await.needs_input
}

/// Every subscriber reads the same events under the same seqs, and
/// `Clients` names them all.
async fn several_subscribers_share_one_log(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut first = Watch::attach(api, &session, interactive()).await;
    let mut second = Watch::attach(api, &session, interactive()).await;
    let clients = first
        .find(|event| match &event.event {
            SessionEvent::Clients { clients } if clients.len() > 1 => Some(
                clients
                    .iter()
                    .map(|client| client.subscription.clone())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .await;
    assert_eq!(clients, [first.id.clone(), second.id.clone()]);

    api.send(&second.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    first.run_ended().await;
    second.run_ended().await;
    assert_eq!(first.resume_point().seq, second.resume_point().seq);
    assert_eq!(first.view, second.view);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Two subscribers answer the same ask at once. One wins, the other is
/// told it lost, and both read who answered.
async fn answer_race_first_wins(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut first = Watch::attach(api, &session, interactive()).await;
    let mut second = Watch::attach(api, &session, interactive()).await;
    api.send(&first.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = first.ask().await;
    let (_, also_asked, _) = second.ask().await;
    assert_eq!(also_asked, id);

    let raced = join(
        api.send(
            &first.id,
            key(SECOND),
            answer(&id, PermissionAnswer::AllowOnce),
        ),
        api.send(&second.id, key(THIRD), answer(&id, PermissionAnswer::Deny)),
    )
    .await;
    let winner = match &raced {
        (Ok(_), lost) if rejected_with(lost, &RejectCode::AlreadyResolved) => first.id.clone(),
        (lost, Ok(_)) if rejected_with(lost, &RejectCode::AlreadyResolved) => second.id.clone(),
        _ => panic!("{RACE_UNDECIDED}: {raced:?}"),
    };
    for watch in [&mut first, &mut second] {
        let resolved = watch.resolved(&id).await;
        assert_eq!(resolved, (AskResolver::Answered, Some(winner.clone())));
    }

    first.run_ended().await;
    api.close(session).await.expect(CLOSE_FAILED);
}

/// An `AutoAllow` subscriber allows the permissions of its own runs only.
/// A run another subscriber started asks that one (decision 5).
async fn auto_allow_answers_only_its_own_runs(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut tui = Watch::attach(api, &session, interactive()).await;
    let auto_allow = subscriber(Attendance::AutoAllow, permissions());
    let mut auto = Watch::attach(api, &session, auto_allow).await;

    api.send(&tui.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, permission) = tui.ask().await;
    assert_eq!(permission.tool_call.0, GUARDED_CALL);
    api.send(&tui.id, key(SECOND), answer(&id, PermissionAnswer::Deny))
        .await
        .expect(SEND_FAILED);
    assert_eq!(
        tui.resolved(&id).await,
        (AskResolver::Answered, Some(tui.id.clone()))
    );
    tui.run_ended().await;
    assert_eq!(tui.call(GUARDED_CALL).status, ToolStatus::Error);
    auto.run_ended().await;

    api.send(&auto.id, key(THIRD), prompt())
        .await
        .expect(SEND_FAILED);
    auto.run_ended().await;
    assert_eq!(auto.asks(), 1);
    assert_eq!(auto.call(SECOND_GUARDED_CALL).status, ToolStatus::Done);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// An ask nobody attached answers waits, even with nobody attached at all,
/// and the session says it needs input. Whoever attaches and renders it
/// finds it in the catch-up and answers it.
async fn unattended_ask_waits(api: &dyn SessionApi, cwd: &Path, starter: Subscriber) {
    let session = open(api, cwd).await;
    let mut started = Watch::attach(api, &session, starter).await;
    api.send(&started.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = started.ask().await;
    assert!(needs_input(api, &session).await);
    api.detach(&started.id).await.expect(DETACH_FAILED);
    assert!(needs_input(api, &session).await);

    let mut returning = Watch::attach(api, &session, interactive()).await;
    assert_eq!(returning.pending(), slice::from_ref(&id));
    assert!(!needs_input(api, &session).await);
    api.send(
        &returning.id,
        key(SECOND),
        answer(&id, PermissionAnswer::AllowOnce),
    )
    .await
    .expect(SEND_FAILED);
    returning.run_ended().await;
    assert_eq!(returning.call(GUARDED_CALL).status, ToolStatus::Done);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Once the last subscriber that answers it leaves, `deny_after` runs, and
/// the ask is denied as unattended. The run goes on. An `AutoAllow` script
/// still attached attends only its own runs, so it changes none of that.
async fn unattended_ask_denied_after(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut starter = Watch::attach(api, &session, interactive()).await;
    let script = subscriber(Attendance::AutoAllow, permissions());
    let mut observer = Watch::attach(api, &session, script).await;
    api.send(&starter.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = starter.ask().await;
    assert!(!needs_input(api, &session).await);
    api.detach(&starter.id).await.expect(DETACH_FAILED);
    assert!(needs_input(api, &session).await);

    assert_eq!(observer.resolved(&id).await, (AskResolver::Timeout, None));
    let (outcome, _) = observer.run_ended().await;
    assert!(matches!(outcome, RunOutcome::Done { .. }), "{outcome:?}");
    assert_eq!(observer.call(GUARDED_CALL).status, ToolStatus::Error);

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A lost stream keeps its subscription for the grace period: its ask
/// still counts as attended, and a rebind from its last seq takes the same
/// id over with nothing missed (decision 15).
async fn dropped_stream_rebinds(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = watch.ask().await;
    let (subscription, resume, view) = watch.drop_stream();
    assert!(!needs_input(api, &session).await);

    let request = subscribe_request(
        &session,
        interactive(),
        Some(resume),
        Some(subscription.clone()),
    );
    let mut back = Watch::subscribe(api, request, view).await;
    assert_eq!(back.id, subscription);
    api.send(
        &back.id,
        key(SECOND),
        answer(&id, PermissionAnswer::AllowOnce),
    )
    .await
    .expect(SEND_FAILED);
    back.run_ended().await;
    assert_eq!(back.call(GUARDED_CALL).status, ToolStatus::Done);

    let watching = subscriber(Attendance::Unattended, AskKinds::default());
    let fresh = Watch::attach(api, &session, watching).await;
    back.read_to(fresh.replayed_at()).await;
    assert_eq!(back.view, fresh.view, "{RESUME_DIVERGED}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A client that drops after any seq and resumes there folds to the view
/// of one that stayed. So does one whose resume point the host cannot
/// serve, from the prefix (decision 21).
async fn resume_from_every_seq(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut stayed = Watch::attach(api, &session, interactive()).await;
    api.send(&stayed.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = stayed.ask().await;
    api.send(
        &stayed.id,
        key(SECOND),
        answer(&id, PermissionAnswer::AllowOnce),
    )
    .await
    .expect(SEND_FAILED);
    stayed.run_ended().await;

    let watching = subscriber(Attendance::Unattended, AskKinds::default());
    let first = stayed.replayed_at().0;
    let last = stayed.resume_point().seq.0;
    for dropped_at in first..=last {
        let resume = ResumePoint {
            epoch: stayed.epoch.clone(),
            seq: Seq(dropped_at),
        };
        let request = subscribe_request(&session, watching.clone(), Some(resume), None);
        let resumed = Watch::subscribe(api, request, stayed.view_at(Seq(dropped_at))).await;
        stayed.read_to(resumed.replayed_at()).await;
        assert_eq!(
            resumed.view, stayed.view,
            "{RESUME_DIVERGED} at {dropped_at}"
        );
        api.detach(&resumed.id).await.expect(DETACH_FAILED);
    }

    let unservable = [
        ResumePoint {
            epoch: LogEpoch(STALE_EPOCH.into()),
            seq: Seq(last),
        },
        ResumePoint {
            epoch: stayed.epoch.clone(),
            seq: Seq(u64::MAX),
        },
    ];
    for resume in unservable {
        let request = subscribe_request(&session, watching.clone(), Some(resume), None);
        let fresh = Watch::subscribe(api, request, SessionView::default()).await;
        stayed.read_to(fresh.replayed_at()).await;
        assert_eq!(fresh.view, stayed.view, "{RESUME_DIVERGED}");
        api.detach(&fresh.id).await.expect(DETACH_FAILED);
    }

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A subscriber that stops reading is dropped instead of buffered: its
/// stream ends without `SessionEnded`, and it resumes and rebinds like
/// after a lost connection.
async fn slow_subscriber_resumes(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut reader = Watch::attach(api, &session, interactive()).await;
    let mut slow = Watch::attach(api, &session, interactive()).await;
    for nth in 0..=SLOW_FEED_CAPACITY {
        let draft = set_draft(format!("{DRAFT} {nth}"), None);
        api.send(&reader.id, key(&format!("{DRAFT_KEY}-{nth}")), draft)
            .await
            .expect(SEND_FAILED);
        reader.drafted().await;
    }

    let read = slow.rest().await;
    assert!(
        !read
            .iter()
            .any(|event| matches!(event.event, SessionEvent::SessionEnded { .. }))
    );
    let (subscription, resume, view) = slow.drop_stream();
    let request = subscribe_request(
        &session,
        interactive(),
        Some(resume),
        Some(subscription.clone()),
    );
    let back = Watch::subscribe(api, request, view).await;
    assert_eq!(back.id, subscription);
    reader.read_to(back.replayed_at()).await;
    assert_eq!(back.view, reader.view, "{RESUME_DIVERGED}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A proposed id is the session's, and one already taken or malformed is
/// refused. A live session lists when it last changed.
async fn proposed_id_is_kept(api: &dyn SessionApi, cwd: &Path) {
    let proposed = SessionId(MakiId::generate().to_string());
    let open_as = |id: &str| new_session(cwd, Some(SessionId(id.into())), StartConfig::default());
    let info = api.open(open_as(&proposed.0)).await.expect(OPEN_FAILED);
    assert_eq!(info.id, proposed);

    let taken = api.open(open_as(&proposed.0)).await;
    assert!(
        rejected_with(&taken, &RejectCode::SessionExists),
        "{taken:?}"
    );
    let malformed = api.open(open_as(BAD_ID)).await;
    assert!(
        rejected_with(&malformed, &RejectCode::InvalidValue),
        "{malformed:?}"
    );
    assert!(listed(api, &info.id).await.updated_at.is_some());

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// What a client starts the session with is its config from the first
/// event, and plan mode gets a plan file on the host.
async fn start_config_applies(api: &dyn SessionApi, cwd: &Path) {
    let config = StartConfig {
        mode: Some(Mode::Plan { path: None }),
        thinking: Some(THINKING_SETTING.into()),
        yolo: Some(true),
        ..StartConfig::default()
    };
    let info = api
        .open(new_session(cwd, None, config))
        .await
        .expect(OPEN_FAILED);
    let watch = Watch::attach(api, &info.id, interactive()).await;
    let config = watch.view.config.clone().expect(NO_CONFIG);
    assert!(
        matches!(config.mode, Mode::Plan { path: Some(_) }),
        "{config:?}"
    );
    assert_eq!(config.thinking.as_deref(), Some(THINKING_SETTING));
    assert!(config.yolo);

    let unreadable = StartConfig {
        thinking: Some(BAD_THINKING.into()),
        ..StartConfig::default()
    };
    let refused = api.open(new_session(cwd, None, unreadable)).await;
    assert!(
        rejected_with(&refused, &RejectCode::InvalidValue),
        "{refused:?}"
    );

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// Thinking, fast, workflow and the context window each land in the
/// session's config, and a resume keeps the window it was capped to.
async fn config_changes_apply(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    let changes = [
        ConfigChange::Thinking {
            thinking: Some(THINKING_SETTING.into()),
        },
        ConfigChange::Fast { on: true },
        ConfigChange::Workflow { on: true },
        ConfigChange::ContextWindow {
            tokens: Some(CONTEXT_CAP),
        },
    ];
    for (name, change) in [FIRST, SECOND, THIRD, FOURTH].into_iter().zip(changes) {
        let configure = Command::Config { change };
        api.send(&watch.id, key(name), configure)
            .await
            .expect(SEND_FAILED);
    }
    let config = watch
        .find(|event| match &event.event {
            SessionEvent::Config { config } if config.context_window.is_some() => {
                Some(config.clone())
            }
            _ => None,
        })
        .await;
    assert_eq!(config.thinking.as_deref(), Some(THINKING_SETTING));
    assert!(config.fast && config.workflow, "{config:?}");
    assert_eq!(config.context_window, Some(CONTEXT_CAP));

    api.send(&watch.id, key(FIFTH), prompt())
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;
    api.close(session.clone()).await.expect(CLOSE_FAILED);
    let resume = OpenSession::Resume {
        id: session,
        cwd: None,
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    };
    let info = api.open(resume).await.expect(OPEN_FAILED);
    let back = Watch::attach(api, &info.id, interactive()).await;
    let config = back.view.config.clone().expect(NO_CONFIG);
    assert_eq!(config.context_window, Some(CONTEXT_CAP), "{CAP_LOST}");

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// A side question streams its answer under its id and names who asked.
/// The same id is refused while that question runs, and a cancel is the
/// last word of the question it stops, whatever it had on its way.
async fn btw_runs_beside_the_session(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    let id = BtwId(BTW_ID.into());
    let ask = || Command::Btw {
        id: id.clone(),
        question: BTW_QUESTION.into(),
    };
    api.send(&watch.id, key(FIRST), ask())
        .await
        .expect(SEND_FAILED);
    let asker = watch
        .find(|event| match &event.event {
            SessionEvent::Btw {
                update: BtwUpdate::Chunk { .. },
                ..
            } => Some(event.by.clone()),
            _ => None,
        })
        .await;
    assert_eq!(asker.as_ref(), Some(&watch.id), "{BTW_NOT_OURS}");

    let again = api.send(&watch.id, key(SECOND), ask()).await;
    assert!(
        rejected_with(&again, &RejectCode::InvalidValue),
        "{again:?}"
    );

    let cancel = Command::Cancel {
        target: CancelTarget::Btw { id: id.clone() },
    };
    api.send(&watch.id, key(THIRD), cancel)
        .await
        .expect(SEND_FAILED);
    api.send(&watch.id, key(FOURTH), prompt())
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;

    let updates: Vec<&BtwUpdate> = watch
        .seen
        .iter()
        .filter_map(|event| match &event.event {
            SessionEvent::Btw { id: of, update } if *of == id => Some(update),
            _ => None,
        })
        .collect();
    assert!(
        matches!(updates.first(), Some(BtwUpdate::Asked { .. })),
        "{updates:?}"
    );
    assert!(
        matches!(updates.last(), Some(BtwUpdate::Failed { .. })),
        "{BTW_NOT_ENDED}: {updates:?}"
    );
    let ended = updates
        .iter()
        .filter(|update| matches!(update, BtwUpdate::Done | BtwUpdate::Failed { .. }))
        .count();
    assert_eq!(ended, 1, "{BTW_NOT_ENDED}: {updates:?}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A session that runs no MCP servers has none to switch.
async fn mcp_toggle_needs_servers(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let watch = Watch::attach(api, &session, interactive()).await;
    let toggle = Command::McpToggle {
        server: MCP_NAME.into(),
        enabled: false,
    };
    let refused = api.send(&watch.id, key(FIRST), toggle).await;
    assert_eq!(refused, Err(unsupported(feature::MCP_TOGGLE)));

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Like `maki -r X` from another folder: the session runs where the client
/// is, its history still reads against where it ran, and its spend carries
/// on from what it stored, shown from the first event.
async fn resume_runs_where_the_client_is(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut first = Watch::attach(api, &session, interactive()).await;
    api.send(&first.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    first.run_ended().await;
    let spent = first.view.root.totals.clone();
    api.close(session.clone()).await.expect(CLOSE_FAILED);

    let elsewhere: PathBuf = cwd.join(ELSEWHERE);
    fs::create_dir_all(&elsewhere).expect(WRITE_FAILED);
    let resume = OpenSession::Resume {
        id: session,
        cwd: Some(elsewhere.clone()),
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    };
    let info = api.open(resume).await.expect(OPEN_FAILED);
    assert_eq!(info.cwd, elsewhere);
    assert_eq!(info.history_cwd.as_deref(), Some(cwd));

    let mut back = Watch::attach(api, &info.id, interactive()).await;
    assert_eq!(back.view.root.totals.usage, spent.usage, "{SPEND_HIDDEN}");
    api.send(&back.id, key(SECOND), prompt())
        .await
        .expect(SEND_FAILED);
    back.run_ended().await;
    assert_eq!(back.view.root.totals.usage.input, 2 * spent.usage.input);

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// A model the host's policy refuses is refused as unknown, at open and as
/// a switch.
async fn model_policy_is_enforced(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let watch = Watch::attach(api, &session, interactive()).await;
    let switch = Command::Config {
        change: ConfigChange::Model {
            model: EXCLUDED_MODEL.into(),
        },
    };
    let refused = api.send(&watch.id, key(FIRST), switch).await;
    assert!(
        rejected_with(&refused, &RejectCode::UnknownModel),
        "{refused:?}"
    );

    let excluded = StartConfig {
        model: Some(EXCLUDED_MODEL.into()),
        ..StartConfig::default()
    };
    let refused = api.open(new_session(cwd, None, excluded)).await;
    assert!(
        rejected_with(&refused, &RejectCode::UnknownModel),
        "{refused:?}"
    );

    api.close(session).await.expect(CLOSE_FAILED);
}

/// The host offers its commands, expands one a prompt leads with, and
/// queues a `/compact` as a compaction.
async fn slash_commands_expand_on_the_host(api: &dyn SessionApi, cwd: &Path) {
    let commands = cwd.join(COMMANDS_DIR);
    fs::create_dir_all(&commands).expect(WRITE_FAILED);
    fs::write(commands.join(REVIEW_FILE), REVIEW_BODY).expect(WRITE_FAILED);
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    let offered: Vec<&str> = watch
        .view
        .commands
        .iter()
        .map(|command| command.name.as_str())
        .collect();
    assert!(
        offered.contains(&COMPACT_NAME) && offered.contains(&REVIEW_NAME),
        "{offered:?}"
    );

    api.send(&watch.id, key(FIRST), prompt_text(REVIEW_COMMAND))
        .await
        .expect(SEND_FAILED);
    let expanded = watch
        .find(|event| match &event.event {
            SessionEvent::MessageCommitted(committed)
                if committed.message.role == Role::User
                    && committed
                        .message
                        .first_text_content()
                        .is_some_and(|text| text.contains(REVIEWED)) =>
            {
                Some(true)
            }
            SessionEvent::RunEnded { .. } if event.origin.is_none() => Some(false),
            _ => None,
        })
        .await;
    assert!(expanded, "{NOT_EXPANDED}");
    watch.run_ended().await;

    let ack = api
        .send(&watch.id, key(SECOND), prompt_text(COMPACT_COMMAND))
        .await;
    assert_eq!(ack, Ok(queued(SECOND)));
    let cause = watch
        .find(|event| match &event.event {
            SessionEvent::RunStarted { cause, .. } if event.origin.is_none() => Some(cause.clone()),
            _ => None,
        })
        .await;
    assert_eq!(
        cause,
        RunCause::Compact {
            item: QueueItemId(SECOND.into())
        }
    );
    watch.run_ended().await;

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Each queued item ends once: by its run's `RunEnded`, or by `ItemDropped`
/// naming why it never ran, whichever way it left the queue.
async fn every_item_ends_once(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    watch
        .find(|event| matches!(event.event, SessionEvent::MessageChunk { .. }).then_some(()))
        .await;
    for item in [SECOND, THIRD, FOURTH] {
        api.send(&watch.id, key(item), prompt())
            .await
            .expect(SEND_FAILED);
    }
    let remove = Command::QueueRemove {
        item: QueueItemId(SECOND.into()),
    };
    api.send(&watch.id, key(FIFTH), remove)
        .await
        .expect(SEND_FAILED);
    let cancel = Command::Cancel {
        target: CancelTarget::Item {
            item: QueueItemId(THIRD.into()),
        },
    };
    api.send(&watch.id, key(SIXTH), cancel)
        .await
        .expect(SEND_FAILED);

    api.close(session).await.expect(CLOSE_FAILED);
    let ends = terminal_facts(watch.rest().await);
    let expected = HashMap::from([
        (QueueItemId(FIRST.into()), vec![None]),
        (QueueItemId(SECOND.into()), vec![Some(DropReason::Removed)]),
        (QueueItemId(THIRD.into()), vec![Some(DropReason::Cancelled)]),
        (
            QueueItemId(FOURTH.into()),
            vec![Some(DropReason::SessionEnded)],
        ),
    ]);
    assert_eq!(ends, expected, "{NOT_ONE_END}");
}

/// A move names the item it goes before, or none for the end, so it lands
/// where asked however the queue changed meanwhile. Naming an item that is
/// not queued is refused like moving one, and changes nothing.
async fn queue_move_names_its_place(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    watch
        .find(|event| matches!(event.event, SessionEvent::MessageChunk { .. }).then_some(()))
        .await;
    let queued = [SECOND, THIRD, FOURTH];
    for item in queued {
        api.send(&watch.id, key(item), prompt())
            .await
            .expect(SEND_FAILED);
    }
    let queue_changed = |event: &Sequenced| match &event.event {
        SessionEvent::Queue { items } => Some(items.len()),
        _ => None,
    };
    while watch.find(queue_changed).await < queued.len() {}
    let move_item = |item: &str, before: Option<&str>| Command::QueueMove {
        item: QueueItemId(item.into()),
        before: before.map(|before| QueueItemId(before.into())),
    };
    let order = |watch: &Watch| -> Vec<String> {
        watch
            .view
            .queue
            .iter()
            .map(|item| item.id.0.clone())
            .collect()
    };

    api.send(&watch.id, key(FIFTH), move_item(FOURTH, Some(SECOND)))
        .await
        .expect(SEND_FAILED);
    watch.find(queue_changed).await;
    assert_eq!(order(&watch), [FOURTH, SECOND, THIRD], "{NOT_MOVED}");

    let unknown = api
        .send(&watch.id, key(SIXTH), move_item(SECOND, Some(NEVER_QUEUED)))
        .await;
    assert!(
        rejected_with(&unknown, &RejectCode::ItemNotQueued),
        "{unknown:?}"
    );

    api.send(&watch.id, key(SEVENTH), move_item(FOURTH, None))
        .await
        .expect(SEND_FAILED);
    watch.find(queue_changed).await;
    assert_eq!(order(&watch), [SECOND, THIRD, FOURTH], "{NOT_MOVED}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// Per item, each fact that ended it: `None` for its run's end, the reason
/// for a drop.
fn terminal_facts(events: &[Sequenced]) -> HashMap<QueueItemId, Vec<Option<DropReason>>> {
    let mut runs: HashMap<&RunId, Vec<&QueueItemId>> = HashMap::new();
    let mut open: Option<&RunId> = None;
    let mut ends: HashMap<QueueItemId, Vec<Option<DropReason>>> = HashMap::new();
    for event in events.iter().filter(|event| event.origin.is_none()) {
        match &event.event {
            SessionEvent::RunStarted { run, cause } => {
                let items = match cause {
                    RunCause::Prompt { items } => items.iter().collect(),
                    RunCause::Compact { item } => vec![item],
                    RunCause::Wake | RunCause::Unknown(_) => Vec::new(),
                };
                runs.insert(run, items);
                open = Some(run);
            }
            SessionEvent::Steered {
                item: Some(item), ..
            } => {
                if let Some(items) = open.and_then(|run| runs.get_mut(run)) {
                    items.push(item);
                }
            }
            SessionEvent::RunEnded { run, .. } => {
                for item in runs.remove(run).unwrap_or_default() {
                    ends.entry(item.clone()).or_default().push(None);
                }
                open = None;
            }
            SessionEvent::ItemDropped { item, reason } => {
                ends.entry(item.clone())
                    .or_default()
                    .push(Some(reason.clone()));
            }
            _ => {}
        }
    }
    ends
}

/// Plugin UI reaches the streams it is for (decision 23). UI a client
/// caused goes to it alone, and UI nobody caused to every subscriber that
/// renders its kind. A call no attached client can answer is refused at
/// once. None of it is logged, so a later catch-up holds none. Each stream
/// keeps the order requests were made in, so a client's next request being
/// a later one proves it missed the earlier.
async fn ui_goes_to_its_audience(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let draws_floats = Subscriber {
        ui: UiSupport {
            floats: true,
            calls: false,
        },
        ..interactive()
    };
    let mut drawing = Watch::attach(api, &session, draws_floats).await;
    let mut plain = Watch::attach(api, &session, interactive()).await;

    for (sent, pressed) in [
        (FIRST, FLASH_KEY),
        (SECOND, FLOAT_KEY),
        (THIRD, BROADCAST_KEY),
    ] {
        api.send(&drawing.id, key(sent), press(pressed))
            .await
            .expect(SEND_FAILED);
    }
    assert_eq!(drawing.ui().await, flash(FLASH_KEY));
    assert_eq!(drawing.ui().await, UiRequest::FloatClose { win: WINDOW });
    assert_eq!(drawing.ui().await, flash(BROADCAST_KEY));
    assert_eq!(plain.ui().await, flash(BROADCAST_KEY), "{NOT_ITS_AUDIENCE}");

    api.send(&plain.id, key(FOURTH), press(CALL_KEY))
        .await
        .expect(SEND_FAILED);
    assert_eq!(plain.ui().await, flash(REFUSED), "{CALL_PARKED}");

    let later = Watch::attach(api, &session, interactive()).await;
    assert!(
        !later
            .caught_up
            .iter()
            .any(|event| matches!(event.event, SessionEvent::Ui { .. })),
        "{UI_LOGGED}"
    );

    api.close(session).await.expect(CLOSE_FAILED);
}

/// The plugins' keymaps, hints and commands are session state, so a client
/// that comes back with no resume point folds them from the prefix.
async fn plugin_lists_survive_a_reconnect(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), press(BIND_KEY))
        .await
        .expect(SEND_FAILED);
    watch
        .find(|event| match &event.event {
            SessionEvent::Commands { commands } if commands.contains(&plugin_command()) => Some(()),
            _ => None,
        })
        .await;
    let (subscription, _, before) = watch.drop_stream();

    let request = subscribe_request(&session, interactive(), None, Some(subscription));
    let back = Watch::subscribe(api, request, SessionView::default()).await;
    assert_eq!(back.view.keymaps, [keymap()], "{LISTS_LOST}");
    assert_eq!(back.view.hints, [hint()], "{LISTS_LOST}");
    assert_eq!(back.view.commands, before.commands, "{LISTS_LOST}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// `Attend` changes the sender's own subscription on its live stream: its
/// pending ask goes unattended at once, and turning `AutoAllow` allows it
/// once in its name (decision 5). Nothing replays.
async fn attend_reroutes_a_pending_ask(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    let me = watch.id.clone();
    api.send(&me, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = watch.ask().await;
    assert!(!needs_input(api, &session).await);

    api.send(&me, key(SECOND), attend(Attendance::Unattended))
        .await
        .expect(SEND_FAILED);
    let announced = watch
        .find(|event| match &event.event {
            SessionEvent::Clients { clients } if event.by.as_ref() == Some(&me) => clients
                .iter()
                .find(|client| client.subscription == me)
                .map(|client| client.subscriber.attendance.clone()),
            _ => None,
        })
        .await;
    assert_eq!(announced, Attendance::Unattended, "{NOT_REANNOUNCED}");
    assert!(needs_input(api, &session).await);

    api.send(&me, key(THIRD), attend(Attendance::AutoAllow))
        .await
        .expect(SEND_FAILED);
    assert_eq!(
        watch.resolved(&id).await,
        (AskResolver::Answered, Some(me.clone()))
    );
    watch.run_ended().await;
    assert_eq!(watch.call(GUARDED_CALL).status, ToolStatus::Done);
    assert!(!watch.replayed(), "{REPLAYED}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A rebind applies its subscriber as `Attend` does, so a client that
/// comes back as `AutoAllow` gets its pending permission allowed once in
/// its name rather than leaving its own run waiting (decision 5).
async fn rebind_applies_its_attendance(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (_, id, _) = watch.ask().await;
    let (me, resume, view) = watch.drop_stream();

    let auto_allow = subscriber(Attendance::AutoAllow, permissions());
    let request = subscribe_request(&session, auto_allow, Some(resume), Some(me.clone()));
    let mut back = Watch::subscribe(api, request, view).await;
    assert_eq!(back.resolved(&id).await, (AskResolver::Answered, Some(me)));
    back.run_ended().await;
    assert_eq!(back.call(GUARDED_CALL).status, ToolStatus::Done);

    api.close(session).await.expect(CLOSE_FAILED);
}

fn transcript_ids(view: &SessionView) -> Vec<MessageId> {
    view.root
        .transcript
        .iter()
        .map(|committed| committed.id.clone())
        .collect()
}

fn resume(session: &SessionId) -> OpenSession {
    OpenSession::Resume {
        id: session.clone(),
        cwd: None,
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    }
}

fn fork(source: &SessionId, at: Option<Cursor>) -> OpenSession {
    OpenSession::Fork {
        source: source.clone(),
        id: None,
        cwd: None,
        at,
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    }
}

fn cursor(message: &str, side: CursorSide) -> Cursor {
    Cursor {
        message: MessageId(message.into()),
        side,
    }
}

/// The ids of the history a fork of `source` at `at` starts with.
async fn forked(api: &dyn SessionApi, source: &SessionId, at: Option<Cursor>) -> Vec<MessageId> {
    let info = api.open(fork(source, at)).await.expect(OPEN_FAILED);
    assert_ne!(info.id, *source);
    let watch = Watch::attach(api, &info.id, interactive()).await;
    api.close(info.id).await.expect(CLOSE_FAILED);
    transcript_ids(&watch.view)
}

fn cancel(target: CancelTarget) -> Command {
    Command::Cancel { target }
}

fn stop_call(call: &str) -> Command {
    cancel(CancelTarget::Tool {
        call: ToolCallId(call.into()),
    })
}

fn stop_subagent(child: &SessionId) -> Command {
    cancel(CancelTarget::Subagent {
        child: child.clone(),
    })
}

/// A run that ended on its own, not by a cancel of the whole run.
fn ended_on_its_own(outcome: &RunOutcome) -> bool {
    matches!(
        outcome,
        RunOutcome::Done {
            reason: DoneReason::EndTurn,
            ..
        }
    )
}

/// A prompt's message has its queue item's id, and every message keeps its
/// id across a close and a reopen, so cursors and replay ids hold. A prompt
/// resent after the reopen, when no ack is cached any more, is known by its
/// message and acts no more.
async fn ids_survive_a_reopen(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut first = Watch::attach(api, &session, interactive()).await;
    api.send(&first.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    first.run_ended().await;
    let told = transcript_ids(&first.view);
    assert_eq!(
        told.first(),
        Some(&MessageId(FIRST.into())),
        "{PROMPT_UNNAMED}"
    );
    api.close(session.clone()).await.expect(CLOSE_FAILED);

    let info = api.open(resume(&session)).await.expect(OPEN_FAILED);
    let mut back = Watch::attach(api, &info.id, interactive()).await;
    assert_eq!(transcript_ids(&back.view), told, "{IDS_CHANGED}");
    let resent = api.send(&back.id, key(FIRST), prompt()).await;
    assert_eq!(resent, Ok(queued(FIRST)));
    api.send(&back.id, key(SECOND), Command::EndInput)
        .await
        .expect(SEND_FAILED);
    back.rest().await;
    assert_eq!(back.runs_started(), 0, "{RESEND_ACTED}");
}

/// A fork starts with the source's history up to its cursor, under the ids
/// the source announced, or with all of it the host can cut when no cursor
/// is given, whether the source is open here or only stored. A cursor the
/// source never announced is refused.
async fn fork_cuts_where_asked(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut source = Watch::attach(api, &session, interactive()).await;
    api.send(&source.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    source.run_ended().await;
    let told = transcript_ids(&source.view);

    let after_prompt = cursor(FIRST, CursorSide::After);
    assert_eq!(forked(api, &session, Some(after_prompt)).await, told[..1]);
    assert_eq!(forked(api, &session, None).await, told);
    let unknown = cursor(UNKNOWN_MESSAGE, CursorSide::Before);
    let refused = api.open(fork(&session, Some(unknown))).await;
    assert!(
        rejected_with(&refused, &RejectCode::InvalidCursor),
        "{refused:?}"
    );

    api.close(session.clone()).await.expect(CLOSE_FAILED);
    assert_eq!(forked(api, &session, None).await, told);
    let before_prompt = cursor(FIRST, CursorSide::Before);
    assert!(forked(api, &session, Some(before_prompt)).await.is_empty());
}

/// A cancel stops the one call it names, and the run goes on to its end.
/// A call that is done, or was never made, is refused as not running.
async fn cancel_tool_stops_one_call(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    assert!(
        info.host.features.contains_key(feature::CANCEL_TOOL),
        "{NOT_ADVERTISED}"
    );
    let mut watch = Watch::attach(api, &info.id, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    watch
        .find(|event| match &event.event {
            SessionEvent::ToolCall { call }
                if call.id.0 == HELD_CALL && call.status == ToolStatus::Running =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

    let stopped = api.send(&watch.id, key(SECOND), stop_call(HELD_CALL)).await;
    assert_eq!(stopped, Ok(CommandAck::Accepted));
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");
    let again = api.send(&watch.id, key(THIRD), stop_call(HELD_CALL)).await;
    assert!(rejected_with(&again, &RejectCode::NotRunning), "{again:?}");
    let never = api
        .send(&watch.id, key(FOURTH), stop_call(UNKNOWN_CALL))
        .await;
    assert!(rejected_with(&never, &RejectCode::NotRunning), "{never:?}");

    api.close(info.id).await.expect(CLOSE_FAILED);
}

async fn subagent_ended(watch: &mut Watch, child: &SessionId) -> SubagentEnd {
    let (end, started_at) = watch
        .find(|event| match &event.event {
            SessionEvent::Subagent {
                origin,
                started_at,
                ended: Some(end),
                ..
            } if origin.child == *child => Some((end.clone(), *started_at)),
            _ => None,
        })
        .await;
    assert!(end.ended_at >= Some(started_at), "{NO_END_TIME}");
    SubagentEnd {
        ended_at: None,
        ..end
    }
}

/// The next subagent the host announces.
async fn announced_child(watch: &mut Watch) -> SessionId {
    watch
        .find(|event| match &event.event {
            SessionEvent::Subagent {
                origin,
                ended: None,
                ..
            } => Some(origin.child.clone()),
            _ => None,
        })
        .await
}

/// The end of a subagent whose control says `reason`, which its parent goes by: a
/// stop is final, and what was cut can be resumed.
fn cut_as(reason: ControlEnd) -> SubagentEnd {
    SubagentEnd {
        status: SubagentStatus::Cancelled,
        summary: Some(reason.to_string()),
        ended_at: None,
    }
}

fn stopped_by_user() -> SubagentEnd {
    cut_as(ControlEnd::Stopped(Cutter::User))
}

/// A stop of a moved call is one of all that runs under it: the subagent that is
/// its own `task`, and the one `nested` in it.
async fn cancel_tool_stops_the_subagent_under_it(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = moved_run(api, cwd).await;
    let child = watch.view.subagents.keys().next().expect(NOT_ANNOUNCED);
    let child = child.clone();

    let stopped = api
        .send(&watch.id, key(SECOND), stop_call(MOVED_CALL))
        .await;
    assert_eq!(stopped, Ok(CommandAck::Accepted));
    assert_eq!(subagent_ended(&mut watch, &child).await, stopped_by_user());
    moved_call_ended(&mut watch).await;
    api.close(session).await.expect(CLOSE_FAILED);
}

/// Esc cuts the turn, and its subagent with it. Nobody stopped that one, so it
/// ends as cancelled.
async fn cancel_all_cuts_the_subagent(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let child = announced_child(&mut watch).await;

    let target = CancelTarget::All;
    api.send(&watch.id, key(SECOND), Command::Cancel { target })
        .await
        .expect(SEND_FAILED);
    let ended = subagent_ended(&mut watch, &child).await;
    assert_eq!(ended, cut_as(ControlEnd::Cancelled));
    api.close(session).await.expect(CLOSE_FAILED);
}

/// A subagent that outlived the run it was opened in, which no longer holds
/// its stop, is cancelled like any other. The moved call it is `nested` in
/// runs on.
async fn cancel_stops_an_outliving_subagent(api: &dyn SessionApi, cwd: &Path, nested: bool) {
    let (session, mut watch) = moved_run(api, cwd).await;
    let subagents = &watch.view.subagents;
    let child = subagents.keys().next().expect(NOT_ANNOUNCED).clone();
    assert_eq!(subagents[&child].ended, None, "{ENDED_WITH_ITS_RUN}");

    let stopped = api
        .send(&watch.id, key(SECOND), stop_subagent(&child))
        .await;
    assert_eq!(stopped, Ok(CommandAck::Accepted));
    assert_eq!(subagent_ended(&mut watch, &child).await, stopped_by_user());
    assert_eq!(watch.view.background.len(), usize::from(nested));

    let again = api.send(&watch.id, key(THIRD), stop_subagent(&child)).await;
    assert!(rejected_with(&again, &RejectCode::NotRunning), "{again:?}");
    api.close(session).await.expect(CLOSE_FAILED);
}

/// Who sends the message that makes the work a run left behind ask.
#[derive(Clone, Copy, PartialEq)]
enum Messenger {
    /// The client whose run started the work.
    Opener,
    /// The client whose run is open.
    Other,
    /// `Other`, once the opener left.
    OtherAlone,
    /// The model of the open run, as `task_message` does.
    OthersModel,
}

/// A subagent that outlived the run it was opened in, as another client's
/// run starts.
struct Outlived {
    session: SessionId,
    /// Whose run opened it.
    opener: Watch,
    /// Whose run starts now.
    other: Watch,
    child: SessionId,
}

impl Outlived {
    async fn open(api: &dyn SessionApi, cwd: &Path, opener: Attendance, other: Attendance) -> Self {
        let session = open(api, cwd).await;
        let opener = Watch::attach(api, &session, subscriber(opener, permissions())).await;
        let mut other = Watch::attach(api, &session, subscriber(other, permissions())).await;
        api.send(&opener.id, key(FIRST), prompt())
            .await
            .expect(SEND_FAILED);
        other.run_ended().await;
        let subagents = &other.view.subagents;
        let child = subagents.keys().next().expect(NOT_ANNOUNCED).clone();
        api.send(&other.id, key(SECOND), prompt_text(FOLLOW_UP))
            .await
            .expect(SEND_FAILED);
        Self {
            session,
            opener,
            other,
            child,
        }
    }

    /// What the subagent answers next, or the ask it waits on first.
    async fn says(&mut self) -> Result<String, AskId> {
        let child = &self.child;
        self.other
            .find(|event| match &event.event {
                SessionEvent::Ask { id, .. } => Some(Err(id.clone())),
                SessionEvent::MessageChunk { delta, .. } => {
                    let origin = event.origin.as_ref()?;
                    (origin.child == *child).then(|| Ok(delta.clone()))
                }
                _ => None,
            })
            .await
    }
}

/// The asks a client that attaches now finds waiting.
async fn waiting_asks(api: &dyn SessionApi, session: &SessionId) -> Vec<AskId> {
    let newcomer = subscriber(Attendance::Interactive, questions());
    Watch::attach(api, session, newcomer).await.pending()
}

/// A subagent opened in a run of a client that attends as `opener` asks while
/// a client of the other attendance runs the session. Only work that
/// `AutoAllow` clients still there gave has it `allowed` unseen. Any other
/// ask waits for someone to answer it, whoever's run is open, and so does
/// the next one, whoever sends the message then (decision 5).
async fn outliving_work_asks(
    api: &dyn SessionApi,
    cwd: &Path,
    opener: Attendance,
    messenger: Messenger,
    allowed: bool,
) {
    let opener_left = messenger == Messenger::OtherAlone;
    let nobody_answers = opener == Attendance::Interactive && opener_left;
    let other = match opener {
        Attendance::AutoAllow => Attendance::Interactive,
        _ => Attendance::AutoAllow,
    };
    let mut work = Outlived::open(api, cwd, opener, other).await;
    if opener_left {
        api.detach(&work.opener.id).await.expect(DETACH_FAILED);
    }
    let sender = match messenger {
        Messenger::Opener => Some(work.opener.id.clone()),
        Messenger::Other | Messenger::OtherAlone => Some(work.other.id.clone()),
        Messenger::OthersModel => None,
    };
    if let Some(sender) = sender {
        streaming_run(&mut work.other).await;
        api.send(&sender, key(THIRD), send_to_subagent(&work.child))
            .await
            .expect(SEND_FAILED);
    }

    let answered = work.says().await;
    assert_eq!(answered.is_ok(), allowed, "{WRONG_CLIENT}: {answered:?}");
    match answered {
        Ok(answer) => assert_eq!(answer, AgentAnswer::AllowOnce.encode()),
        Err(ask) => {
            assert_eq!(
                needs_input(api, &work.session).await,
                nobody_answers,
                "{WRONG_CLIENT}"
            );
            let returning = Watch::attach(api, &work.session, interactive()).await;
            assert_eq!(returning.pending(), slice::from_ref(&ask));
            api.send(
                &returning.id,
                key(FOURTH),
                answer(&ask, PermissionAnswer::Deny),
            )
            .await
            .expect(SEND_FAILED);
            let denied = work.says().await;
            assert_eq!(denied, Ok(AgentAnswer::Deny.encode()), "{ANSWER_LOST}");
            if !opener_left {
                let again = send_to_subagent(&work.child);
                api.send(&work.opener.id, key(FIFTH), again)
                    .await
                    .expect(SEND_FAILED);
                let answered = work.says().await;
                assert!(answered.is_err(), "{LOOSENED}: {answered:?}");
            }
        }
    }

    api.close(work.session).await.expect(CLOSE_FAILED);
}

/// A client that turns `AutoAllow`, by `Attend` or as it `rebinds`, allows
/// once the pending ask of its own background work, though it came up in
/// another client's run. That other client's own switch leaves it.
async fn switch_covers_a_background_ask(api: &dyn SessionApi, cwd: &Path, rebinds: bool) {
    let interactive = Attendance::Interactive;
    let mut work = Outlived::open(api, cwd, interactive.clone(), interactive).await;
    streaming_run(&mut work.other).await;
    api.send(&work.opener.id, key(THIRD), send_to_subagent(&work.child))
        .await
        .expect(SEND_FAILED);
    let ask = work.says().await.expect_err(NOT_ASKED);

    api.send(&work.other.id, key(FOURTH), attend(Attendance::AutoAllow))
        .await
        .expect(SEND_FAILED);
    let waiting = waiting_asks(api, &work.session).await;
    assert_eq!(waiting, slice::from_ref(&ask), "{NOT_SWITCHED}");

    let Outlived {
        session,
        opener,
        mut other,
        ..
    } = work;
    let me = opener.id.clone();
    // Held to the end, so the client that came back stays attached.
    let _back = if rebinds {
        let (_, resume, view) = opener.drop_stream();
        let auto_allow = subscriber(Attendance::AutoAllow, permissions());
        let request = subscribe_request(&session, auto_allow, Some(resume), Some(me.clone()));
        Watch::subscribe(api, request, view).await
    } else {
        api.send(&me, key(FIFTH), attend(Attendance::AutoAllow))
            .await
            .expect(SEND_FAILED);
        opener
    };
    let waiting = waiting_asks(api, &session).await;
    assert_eq!(waiting, Vec::<AskId>::new(), "{NOT_SWITCHED}");
    assert_eq!(
        other.resolved(&ask).await,
        (AskResolver::Answered, Some(me))
    );

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A call one client's run moved to the background asks a question while an
/// `AutoAllow` client's run is open. Returns the session, the client whose
/// call it is, unless it `leaves` first, the other one, and the question.
async fn background_question(
    api: &dyn SessionApi,
    cwd: &Path,
    leaves: bool,
) -> (SessionId, Watch, Watch, AskId) {
    let mut asking = new_session(cwd, None, StartConfig::default());
    if let OpenSession::New { policy, .. } = &mut asking {
        policy.questions = QuestionMode::Ask;
    }
    let session = api.open(asking).await.expect(OPEN_FAILED).id;
    let tui = subscriber(Attendance::Interactive, questions());
    let opener = Watch::attach(api, &session, tui).await;
    let script = subscriber(Attendance::AutoAllow, questions());
    let mut other = Watch::attach(api, &session, script).await;
    api.send(&opener.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    other.run_ended().await;
    if leaves {
        api.detach(&opener.id).await.expect(DETACH_FAILED);
    }
    api.send(&other.id, key(SECOND), prompt_text(FOLLOW_UP))
        .await
        .expect(SEND_FAILED);
    let ask = other
        .find(|event| match &event.event {
            SessionEvent::Ask {
                id,
                ask: Ask::Question { .. },
            } => Some(id.clone()),
            _ => None,
        })
        .await;
    (session, opener, other, ask)
}

/// The `AutoAllow` client attends the questions of its own runs, so one that
/// went by the open run would not need input.
async fn background_question_follows_its_client(api: &dyn SessionApi, cwd: &Path) {
    let (session, _opener, _other, _) = background_question(api, cwd, true).await;
    assert!(needs_input(api, &session).await, "{WRONG_CLIENT}");
    api.close(session).await.expect(CLOSE_FAILED);
}

/// Another client's run ends while the question waits, and the answer still
/// reaches the call that asked.
async fn background_question_outlives_another_run(api: &dyn SessionApi, cwd: &Path) {
    let (session, opener, mut other, ask) = background_question(api, cwd, false).await;
    api.send(&other.id, key(THIRD), cancel(CancelTarget::All))
        .await
        .expect(SEND_FAILED);
    other.run_ended().await;
    let waiting = waiting_asks(api, &session).await;
    assert_eq!(waiting, slice::from_ref(&ask), "{QUESTION_LOST}");

    let answer = AskAnswer::Question {
        answers: vec![vec![COLOR.into()]],
    };
    api.send(&opener.id, key(FOURTH), Command::Answer { ask, answer })
        .await
        .expect(SEND_FAILED);
    moved_call_ended(&mut other).await;
    let output = other.call(MOVED_CALL).output.as_ref().expect(NO_SUCH_CALL);
    assert!(output.text.contains(COLOR), "{output:?}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// A cancel stops the one subagent it names, which ends cancelled, and its
/// parent run goes on to its end. A subagent that ended, or was never
/// announced, is refused as not running.
async fn cancel_subagent_stops_it(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    assert!(
        info.host.features.contains_key(feature::CANCEL_SUBAGENT),
        "{NOT_ADVERTISED}"
    );
    let mut watch = Watch::attach(api, &info.id, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let child = announced_child(&mut watch).await;

    let stopped = api
        .send(&watch.id, key(SECOND), stop_subagent(&child))
        .await;
    assert_eq!(stopped, Ok(CommandAck::Accepted));
    assert_eq!(subagent_ended(&mut watch, &child).await, stopped_by_user());
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");
    let again = api.send(&watch.id, key(THIRD), stop_subagent(&child)).await;
    assert!(rejected_with(&again, &RejectCode::NotRunning), "{again:?}");
    let nobody = SessionId(UNKNOWN_CHILD.into());
    let never = api
        .send(&watch.id, key(FOURTH), stop_subagent(&nobody))
        .await;
    assert!(rejected_with(&never, &RejectCode::NotRunning), "{never:?}");

    api.close(info.id).await.expect(CLOSE_FAILED);
}

fn send_to_subagent(child: &SessionId) -> Command {
    Command::SubagentSend {
        child: child.clone(),
        input: PromptInput {
            text: PROMPT.into(),
            images: Vec::new(),
        },
    }
}

/// A message for a running subagent lands in its inbox, which only a live
/// one takes, and the subagent consumes it under its own settings. One that
/// ended, or was never announced, is not running.
async fn subagent_send_reaches_it(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    assert!(
        info.host.features.contains_key(feature::SUBAGENT_SEND),
        "{NOT_ADVERTISED}"
    );
    let mut watch = Watch::attach(api, &info.id, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let child = announced_child(&mut watch).await;

    let sent = api
        .send(&watch.id, key(SECOND), send_to_subagent(&child))
        .await;
    assert_eq!(sent, Ok(CommandAck::Accepted));
    let nobody = SessionId(UNKNOWN_CHILD.into());
    let never = api
        .send(&watch.id, key(THIRD), send_to_subagent(&nobody))
        .await;
    assert!(rejected_with(&never, &RejectCode::NotRunning), "{never:?}");

    // The held call ends once its subagent took the message, which lets the
    // run go on to its reply.
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");
    let held = watch.call(HELD_CALL);
    let output = held.output.as_ref().expect(NO_SUCH_CALL);
    let options = subagent_options();
    let consumed = took(PROMPT, options.thinking, options.fast);
    assert!(output.text.contains(&consumed), "{output:?}");
    let late = api
        .send(&watch.id, key(FOURTH), send_to_subagent(&child))
        .await;
    assert!(rejected_with(&late, &RejectCode::NotRunning), "{late:?}");

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// A client's MCP server the host would not run as given, of a transport it
/// cannot speak or under a name another one has, fails the open and names
/// the server, rather than going missing from the tools.
async fn mcp_servers_are_checked_at_open(api: &dyn SessionApi, cwd: &Path) {
    let stdio = McpServerConfig::Stdio {
        name: MCP_NAME.into(),
        command: MCP_COMMAND.into(),
        args: Vec::new(),
        env: Vec::new(),
    };
    let sse = McpServerConfig::Sse {
        name: MCP_NAME.into(),
        url: MCP_URL.into(),
        headers: Vec::new(),
    };
    for mcp_servers in [vec![sse], vec![stdio.clone(), stdio]] {
        let open = OpenSession::New {
            id: None,
            cwd: cwd.to_path_buf(),
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers,
        };
        let refused = api.open(open).await;
        let Err(ApiError::Rejected {
            code: RejectCode::InvalidValue,
            message,
        }) = &refused
        else {
            panic!("{MCP_DROPPED}: {refused:?}");
        };
        assert!(message.contains(MCP_NAME), "{message}");
    }
}

/// The root run that starts next, once its turn streams.
async fn streaming_run(watch: &mut Watch) -> RunId {
    let run = watch
        .find(|event| match &event.event {
            SessionEvent::RunStarted { run, .. } if event.origin.is_none() => Some(run.clone()),
            _ => None,
        })
        .await;
    watch
        .find(|event| matches!(event.event, SessionEvent::MessageChunk { .. }).then_some(()))
        .await;
    run
}

/// The cause of the root run that starts next.
async fn next_cause(watch: &mut Watch) -> RunCause {
    watch
        .find(|event| match &event.event {
            SessionEvent::RunStarted { cause, .. } if event.origin.is_none() => Some(cause.clone()),
            _ => None,
        })
        .await
}

fn prompted(keys: &[&str]) -> RunCause {
    RunCause::Prompt {
        items: keys.iter().map(|key| QueueItemId((*key).into())).collect(),
    }
}

/// A prompt queued while the model works joins the run at its next turn
/// boundary: it leaves the queue as `Steered`, the model reads it, and the
/// run's end is its end too.
async fn queued_prompt_steers_the_run(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    held_call_runs(&mut watch).await;

    api.send(&watch.id, key(SECOND), prompt_text(FOLLOW_UP))
        .await
        .expect(SEND_FAILED);
    api.send(&watch.id, key(THIRD), stop_call(HELD_CALL))
        .await
        .expect(SEND_FAILED);
    let steered = watch
        .find(|event| match &event.event {
            SessionEvent::Steered {
                kind: SteerKind::Interrupted,
                item,
                ..
            } => Some((item.clone(), event.by.clone())),
            _ => None,
        })
        .await;
    assert_eq!(
        steered,
        (Some(QueueItemId(SECOND.into())), Some(watch.id.clone())),
        "{NOT_STEERED}"
    );
    let remove = Command::QueueRemove {
        item: QueueItemId(SECOND.into()),
    };
    let removed = api.send(&watch.id, key(FOURTH), remove).await;
    assert!(
        rejected_with(&removed, &RejectCode::ItemNotQueued),
        "{removed:?}"
    );
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{CUT_BY_REMOVE}: {outcome:?}");
    assert!(watch.view.queue.is_empty(), "{NOT_STEERED}");
    let causes: Vec<&RunCause> = watch.view.root.runs.iter().map(|run| &run.cause).collect();
    assert_eq!(causes, [&prompted(&[FIRST, SECOND])], "{NOT_STEERED}");
    assert!(read_under_its_key(&watch.view, SECOND), "{NOT_READ}");

    api.close(session).await.expect(CLOSE_FAILED);
    assert_eq!(
        terminal_facts(watch.rest().await),
        HashMap::from([
            (QueueItemId(FIRST.into()), vec![None]),
            (QueueItemId(SECOND.into()), vec![None]),
        ]),
        "{NOT_ONE_END}"
    );
}

/// Prompts that queued up behind a run its cancel cut short, before any
/// turn boundary could take them, go out together as the next run.
async fn queued_prompts_share_one_run(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let run = streaming_run(&mut watch).await;
    for item in [SECOND, THIRD] {
        api.send(&watch.id, key(item), prompt_text(FOLLOW_UP))
            .await
            .expect(SEND_FAILED);
    }

    api.send(&watch.id, key(FOURTH), cancel(CancelTarget::Run { run }))
        .await
        .expect(SEND_FAILED);
    let (cut, _) = watch.run_ended().await;
    assert!(
        matches!(
            cut,
            RunOutcome::Done {
                reason: DoneReason::Cancelled,
                ..
            }
        ),
        "{cut:?}"
    );
    assert_eq!(
        next_cause(&mut watch).await,
        prompted(&[SECOND, THIRD]),
        "{NOT_BATCHED}"
    );
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");

    api.close(session).await.expect(CLOSE_FAILED);
    watch.rest().await;
    assert_eq!(watch.runs_started(), 2, "{NOT_BATCHED}");
}

/// A steer joins the run in flight at its next turn boundary though it was
/// sent under another mode, and never cancels the run.
async fn steer_joins_the_run(api: &dyn SessionApi, cwd: &Path) {
    let info = opened(api, cwd).await;
    assert!(
        info.host.features.contains_key(feature::STEER),
        "{NOT_ADVERTISED}"
    );
    let mut watch = Watch::attach(api, &info.id, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    held_call_runs(&mut watch).await;
    let plan = Command::Config {
        change: ConfigChange::Mode {
            mode: Mode::Plan { path: None },
        },
    };
    let switched = api.send(&watch.id, key(SECOND), plan).await;
    assert_eq!(switched, Ok(CommandAck::Accepted));

    let steer = Command::Steer {
        input: PromptInput {
            text: FOLLOW_UP.into(),
            images: Vec::new(),
        },
    };
    let ack = api.send(&watch.id, key(THIRD), steer).await;
    assert_eq!(ack, Ok(queued(THIRD)));
    let marked = watch
        .find(|event| match &event.event {
            SessionEvent::Queue { items } => items
                .iter()
                .find(|queued| queued.id.0 == THIRD)
                .map(|queued| queued.steer),
            _ => None,
        })
        .await;
    assert!(marked, "{NOT_MARKED}");
    api.send(&watch.id, key(FOURTH), stop_call(HELD_CALL))
        .await
        .expect(SEND_FAILED);
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{NOT_JOINED}: {outcome:?}");
    let causes: Vec<&RunCause> = watch.view.root.runs.iter().map(|run| &run.cause).collect();
    assert_eq!(causes, [&prompted(&[FIRST, THIRD])], "{NOT_JOINED}");
    assert!(read_under_its_key(&watch.view, THIRD), "{NOT_READ}");

    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// A remove sent as the run reaches the turn boundary that takes its item
/// never cuts the run, whichever comes first: a removed item drops, and one
/// the run took is refused and ends with the run.
async fn remove_never_cuts_the_run(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    held_call_runs(&mut watch).await;
    api.send(&watch.id, key(SECOND), prompt_text(FOLLOW_UP))
        .await
        .expect(SEND_FAILED);
    api.send(&watch.id, key(THIRD), stop_call(HELD_CALL))
        .await
        .expect(SEND_FAILED);
    let remove = Command::QueueRemove {
        item: QueueItemId(SECOND.into()),
    };
    let removed = api.send(&watch.id, key(FOURTH), remove).await;
    let joined = rejected_with(&removed, &RejectCode::ItemNotQueued);
    assert!(joined || removed == Ok(CommandAck::Accepted), "{removed:?}");

    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{CUT_BY_REMOVE}: {outcome:?}");
    let (items, second_end) = if joined {
        (&[FIRST, SECOND][..], None)
    } else {
        (&[FIRST][..], Some(DropReason::Removed))
    };
    let causes: Vec<&RunCause> = watch.view.root.runs.iter().map(|run| &run.cause).collect();
    assert_eq!(causes, [&prompted(items)], "{CUT_BY_REMOVE}");

    api.close(session).await.expect(CLOSE_FAILED);
    assert_eq!(
        terminal_facts(watch.rest().await),
        HashMap::from([
            (QueueItemId(FIRST.into()), vec![None]),
            (QueueItemId(SECOND.into()), vec![second_end]),
        ]),
        "{NOT_ONE_END}"
    );
}

/// Waits for the held call of the run in flight to start.
async fn held_call_runs(watch: &mut Watch) {
    watch
        .find(|event| match &event.event {
            SessionEvent::ToolCall { call }
                if call.id.0 == HELD_CALL && call.status == ToolStatus::Running =>
            {
                Some(())
            }
            _ => None,
        })
        .await;
}

/// Whether the transcript holds the user message of the follow up sent
/// under `item`, by the key it was sent under.
fn read_under_its_key(view: &SessionView, item: &str) -> bool {
    view.root.transcript.iter().any(|committed| {
        committed.id.0 == item
            && committed.message.role == Role::User
            && committed
                .message
                .first_text_content()
                .is_some_and(|text| text.contains(FOLLOW_UP))
    })
}

/// A tool's live output reaches subscribers while the run says nothing
/// else, as a long `bash` streams: the host samples the buffer whenever it
/// changes, not only on the agent's next event.
async fn live_output_streams_while_quiet(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    while body_lines(&watch.view, LIVE_CALL) != LIVE_LINES {
        watch
            .find(|event| match &event.event {
                SessionEvent::ToolBody { call, .. } if call.0 == LIVE_CALL => Some(()),
                _ => None,
            })
            .await;
    }
    assert_eq!(
        watch.call(LIVE_CALL).status,
        ToolStatus::Running,
        "{NOT_LIVE}"
    );

    let stopped = api.send(&watch.id, key(SECOND), stop_call(LIVE_CALL)).await;
    assert_eq!(stopped, Ok(CommandAck::Accepted));
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");

    api.close(session).await.expect(CLOSE_FAILED);
}

/// The plain text of a root call's body, line by line.
pub fn body_lines(view: &SessionView, call: &str) -> Vec<String> {
    view.root
        .calls
        .get(&ToolCallId(call.into()))
        .and_then(|state| state.body.as_ref())
        .map(|body| {
            body.lines
                .iter()
                .map(|line| line.spans.iter().map(|span| span.text.as_str()).collect())
                .collect()
        })
        .unwrap_or_default()
}

/// What a subscriber folded through a retry and a cancel is the history
/// the host stored: the retry dropped what streamed before it, and the cut
/// turn reads the same live as reopened.
async fn retry_and_cancel_keep_the_transcript(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    watch
        .find(|event| matches!(event.event, SessionEvent::Retry { .. }).then_some(()))
        .await;
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");

    api.send(&watch.id, key(SECOND), prompt_text(FOLLOW_UP))
        .await
        .expect(SEND_FAILED);
    let run = streaming_run(&mut watch).await;
    api.send(&watch.id, key(THIRD), cancel(CancelTarget::Run { run }))
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;
    api.close(session.clone()).await.expect(CLOSE_FAILED);

    let info = api.open(resume(&session)).await.expect(OPEN_FAILED);
    let stored = Watch::attach(api, &info.id, interactive()).await;
    assert_eq!(
        watch.view.root.transcript, stored.view.root.transcript,
        "{TRANSCRIPT_DIVERGED}"
    );
    api.close(info.id).await.expect(CLOSE_FAILED);
}

/// A model that declines ends the run at once. Whoever watched it begin sees
/// that replaced, and hears why.
async fn declined_reply_is_taken_back(api: &dyn SessionApi, cwd: &Path) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let streamed = watch
        .find(|event| match &event.event {
            SessionEvent::MessageChunk { message, .. } => Some(message.clone()),
            _ => None,
        })
        .await;
    let declined = Some(StopReason::Unknown(json!(REFUSAL)));
    watch
        .find(|event| match &event.event {
            SessionEvent::Usage { stop_reason, .. } if *stop_reason == declined => Some(()),
            _ => None,
        })
        .await;
    watch
        .find(|event| matches!(event.event, SessionEvent::Notice { .. }).then_some(()))
        .await;
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");

    assert!(watch.view.root.streaming.is_empty());
    let last = watch.view.root.transcript.last().unwrap();
    assert_eq!(last.id, streamed);
    assert_eq!(last.message.content, Message::empty_marker().content);
    api.close(session).await.expect(CLOSE_FAILED);
}

/// Runs the prompt whose call moves, to the end of its run.
async fn moved_run(api: &dyn SessionApi, cwd: &Path) -> (SessionId, Watch) {
    let session = open(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");
    (session, watch)
}

/// Reads until the moved call ended and left the background list.
async fn moved_call_ended(watch: &mut Watch) {
    while watch.call(MOVED_CALL).backgrounded || !watch.view.background.is_empty() {
        watch.find(|_| Some(())).await;
    }
}

/// The moved call ended once, as `status` with `text`, and the list named it
/// from its move to its end.
fn assert_ended_once(watch: &Watch, status: &ToolStatus, text: &str) {
    let ends = watch
        .seen
        .iter()
        .filter(|event| {
            matches!(&event.event, SessionEvent::ToolCall { call } if call.ended_at.is_some())
        })
        .count();
    assert_eq!(ends, 1, "{NOT_ONE_FINAL}");
    let call = watch.call(MOVED_CALL);
    assert_eq!(call.status, *status);
    assert_eq!(
        call.output.as_ref().map(|output| output.text.as_str()),
        Some(text)
    );
    assert!(!call.backgrounded);
    assert!(call.moved_at.is_some() && call.moved_at <= call.ended_at);
    let lists: Vec<Vec<(&str, Option<u64>)>> = watch
        .seen
        .iter()
        .filter_map(|event| match &event.event {
            SessionEvent::Background { tasks } => Some(
                tasks
                    .iter()
                    .map(|task| (task.call.0.as_str(), Some(task.started_at)))
                    .collect(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        lists,
        [vec![(MOVED_CALL, call.moved_at)], Vec::new()],
        "{NOT_LISTED_WHILE_IT_RAN}"
    );
}

/// A moved call's end reaches a client with no UI attached to the session,
/// also when its work ended before the client heard that it moved.
async fn moved_call_ends_on_its_own(
    api: &dyn SessionApi,
    cwd: &Path,
    status: ToolStatus,
    text: &str,
) {
    let (session, mut watch) = moved_run(api, cwd).await;
    moved_call_ended(&mut watch).await;
    assert_ended_once(&watch, &status, text);
    api.close(session).await.expect(CLOSE_FAILED);
}

/// A cancel stops a call whose run is over. A client that attaches meanwhile
/// finds it in the background, and one that attaches after finds it ended.
async fn moved_call_is_cancelled(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = moved_run(api, cwd).await;
    assert_eq!(watch.view.background.len(), 1, "{NOT_LISTED_WHILE_IT_RAN}");
    let during = Watch::attach(api, &session, interactive()).await;
    assert_eq!(
        during.view.background, watch.view.background,
        "{BACKGROUND_LOST}"
    );

    let stopped = api
        .send(&watch.id, key(SECOND), stop_call(MOVED_CALL))
        .await;
    assert_eq!(stopped, Ok(CommandAck::Accepted));
    moved_call_ended(&mut watch).await;
    assert_ended_once(&watch, &ToolStatus::Cancelled, STOPPED);
    let again = api.send(&watch.id, key(THIRD), stop_call(MOVED_CALL)).await;
    assert!(rejected_with(&again, &RejectCode::NotRunning), "{again:?}");

    let after = Watch::attach(api, &session, interactive()).await;
    assert!(after.view.background.is_empty(), "{BACKGROUND_LOST}");
    assert_eq!(
        after.view.root.calls, watch.view.root.calls,
        "{BACKGROUND_LOST}"
    );
    api.close(session).await.expect(CLOSE_FAILED);
}

/// A lost call reads as failed, and the line its next run commits says why.
async fn moved_call_is_lost(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = moved_run(api, cwd).await;
    moved_call_ended(&mut watch).await;
    assert_ended_once(&watch, &ToolStatus::Error, DETACHED_RECEIPT);

    api.send(&watch.id, key(SECOND), prompt_text(FOLLOW_UP))
        .await
        .expect(SEND_FAILED);
    let end = watch
        .find(|event| match &event.event {
            SessionEvent::Observation { end, .. } => Some(end.clone()),
            _ => None,
        })
        .await;
    assert_eq!(end, Some(TaskEnd::Lost));
    watch.run_ended().await;
    api.close(session).await.expect(CLOSE_FAILED);
}

/// Closing a session stops its background work, whose own word would come too
/// late, so the host ends it before the session.
async fn moved_call_ends_with_its_session(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = moved_run(api, cwd).await;
    api.close(session).await.expect(CLOSE_FAILED);
    watch.rest().await;
    assert_ended_once(&watch, &ToolStatus::Cancelled, DETACHED_RECEIPT);
    assert!(
        matches!(
            watch.seen.last().map(|event| &event.event),
            Some(SessionEvent::SessionEnded { .. })
        ),
        "{ENDED_TOO_LATE}"
    );
}

async fn open_waking(api: &dyn SessionApi, cwd: &Path) -> SessionId {
    let waking = OpenSession::New {
        id: None,
        cwd: cwd.to_path_buf(),
        policy: Policy {
            background: BackgroundMode::Wake,
            ..policy()
        },
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    };
    let info = api.open(waking).await.expect(OPEN_FAILED);
    for feature in [feature::BACKGROUND_WAKE, feature::HOLD_WAKES] {
        assert!(info.host.features.contains_key(feature), "{NOT_ADVERTISED}");
    }
    info.id
}

/// [`moved_run`] in a session that wakes, whose client sent `before` first.
async fn waking_run(
    api: &dyn SessionApi,
    cwd: &Path,
    before: Option<Command>,
) -> (SessionId, Watch) {
    let session = open_waking(api, cwd).await;
    let mut watch = Watch::attach(api, &session, interactive()).await;
    if let Some(before) = before {
        let sent = api.send(&watch.id, key(SEVENTH), before).await;
        assert_eq!(sent, Ok(CommandAck::Accepted));
    }
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");
    (session, watch)
}

fn hold(on: bool) -> Command {
    Command::HoldWakes { on }
}

/// Closes the session. By then it ran `causes`, and its model read the result of
/// the moved call once.
async fn assert_told_once(
    api: &dyn SessionApi,
    session: SessionId,
    mut watch: Watch,
    causes: &[RunCause],
) {
    api.close(session).await.expect(CLOSE_FAILED);
    watch.rest().await;
    let ran: Vec<&RunCause> = watch.view.root.runs.iter().map(|run| &run.cause).collect();
    assert_eq!(ran, causes.iter().collect::<Vec<_>>(), "{NOT_WOKEN}");
    let told = watch.seen.iter().filter(|event| {
        matches!(&event.event, SessionEvent::MessageCommitted(committed)
            if committed.message.settles().is_some())
    });
    assert_eq!(told.count(), 1, "{NOT_TOLD_ONCE}");
}

/// The run is nobody's, and like any other for whoever watches.
async fn result_wakes_an_idle_session(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = waking_run(api, cwd, None).await;
    let woken = watch
        .find(|event| match &event.event {
            SessionEvent::RunStarted { cause, .. } => Some((cause.clone(), event.by.clone())),
            _ => None,
        })
        .await;
    assert_eq!(woken, (RunCause::Wake, None), "{NOT_WOKEN}");
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");
    assert_told_once(api, session, watch, &[prompted(&[FIRST]), RunCause::Wake]).await;
}

/// Nothing is left to wake for, also once nobody holds any more.
async fn prompt_sent_first_takes_the_result_along(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = waking_run(api, cwd, Some(hold(true))).await;
    moved_call_ended(&mut watch).await;
    for (item, holds) in [(SECOND, FOURTH), (THIRD, FIFTH)] {
        api.send(&watch.id, key(item), prompt_text(FOLLOW_UP))
            .await
            .expect(SEND_FAILED);
        assert_eq!(next_cause(&mut watch).await, prompted(&[item]));
        watch.run_ended().await;
        let released = api.send(&watch.id, key(holds), hold(false)).await;
        assert_eq!(released, Ok(CommandAck::Accepted));
    }
    let causes = [FIRST, SECOND, THIRD].map(|item| prompted(&[item]));
    assert_told_once(api, session, watch, &causes).await;
}

/// Each client holds for itself. One that is gone holds as long as it could still
/// come back.
async fn hold_puts_wakes_off(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = waking_run(api, cwd, Some(hold(true))).await;
    let other = Watch::attach(api, &session, interactive()).await;
    let held = api.send(&other.id, key(SECOND), hold(true)).await;
    assert_eq!(held, Ok(CommandAck::Accepted));
    moved_call_ended(&mut watch).await;
    let released = api.send(&watch.id, key(THIRD), hold(false)).await;
    assert_eq!(released, Ok(CommandAck::Accepted));

    let (gone, ..) = other.drop_stream();
    let is_gone = watch
        .find(|event| match &event.event {
            SessionEvent::Clients { clients } => clients
                .iter()
                .all(|client| client.subscription != gone)
                .then_some(true),
            SessionEvent::RunStarted { .. } => Some(false),
            _ => None,
        })
        .await;
    assert!(is_gone, "{HOLD_IGNORED}");
    assert_eq!(next_cause(&mut watch).await, RunCause::Wake, "{NOT_WOKEN}");
    watch.run_ended().await;
    assert_told_once(api, session, watch, &[prompted(&[FIRST]), RunCause::Wake]).await;
}

/// The result comes long before the ask of other background work times out.
async fn ask_puts_wakes_off(api: &dyn SessionApi, cwd: &Path) {
    let session = open_waking(api, cwd).await;
    let renders_nothing = subscriber(Attendance::Interactive, AskKinds::default());
    let mut watch = Watch::attach(api, &session, renders_nothing).await;
    api.send(&watch.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    watch.run_ended().await;
    let is_settled = watch
        .find(|event| match &event.event {
            SessionEvent::AskResolved { .. } => Some(true),
            SessionEvent::RunStarted { .. } => Some(false),
            _ => None,
        })
        .await;
    assert!(is_settled, "{ASK_IGNORED}");
    assert_eq!(next_cause(&mut watch).await, RunCause::Wake, "{NOT_WOKEN}");
    watch.run_ended().await;
    assert_told_once(api, session, watch, &[prompted(&[FIRST]), RunCause::Wake]).await;
}

/// Nobody sent the run, yet it is the user's: what is typed meanwhile joins it,
/// and so does another client's steer. Its end is theirs.
async fn prompts_typed_in_a_woken_run_join_it(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = waking_run(api, cwd, None).await;
    let other = Watch::attach(api, &session, interactive()).await;
    assert_eq!(next_cause(&mut watch).await, RunCause::Wake, "{NOT_WOKEN}");
    held_call_runs(&mut watch).await;

    api.send(&watch.id, key(SECOND), prompt_text(FOLLOW_UP))
        .await
        .expect(SEND_FAILED);
    let steer = Command::Steer {
        input: PromptInput {
            text: FOLLOW_UP.into(),
            images: Vec::new(),
        },
    };
    api.send(&other.id, key(THIRD), steer)
        .await
        .expect(SEND_FAILED);
    api.send(&watch.id, key(FOURTH), stop_call(HELD_CALL))
        .await
        .expect(SEND_FAILED);
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");
    assert!(watch.view.queue.is_empty(), "{NOT_STEERED}");
    for item in [SECOND, THIRD] {
        assert!(read_under_its_key(&watch.view, item), "{NOT_READ}");
        assert_eq!(
            terminal_facts(&watch.seen).get(&QueueItemId(item.into())),
            Some(&vec![None]),
            "{NOT_ONE_END}"
        );
    }
    let causes = [prompted(&[FIRST]), prompted(&[THIRD, SECOND])];
    assert_told_once(api, session, watch, &causes).await;
}

/// It waits under a hold like the wake behind it.
async fn requested_compaction_runs_before_the_wake(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = waking_run(api, cwd, Some(hold(true))).await;
    moved_call_ended(&mut watch).await;
    set_draft_heard(api, &mut watch).await;
    assert_eq!(watch.runs_started(), 1, "{HOLD_IGNORED}");

    let released = api.send(&watch.id, key(THIRD), hold(false)).await;
    assert_eq!(released, Ok(CommandAck::Accepted));
    let compaction = next_cause(&mut watch).await;
    assert!(
        matches!(compaction, RunCause::Compact { .. }),
        "{compaction:?}"
    );
    let (outcome, _) = watch.run_ended().await;
    assert!(
        matches!(
            outcome,
            RunOutcome::Done {
                reason: DoneReason::Compact,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(next_cause(&mut watch).await, RunCause::Wake, "{NOT_WOKEN}");
    watch.run_ended().await;
    let causes = [prompted(&[FIRST]), compaction, RunCause::Wake];
    assert_told_once(api, session, watch, &causes).await;
}

/// All the session said by now came through before the draft.
async fn set_draft_heard(api: &dyn SessionApi, watch: &mut Watch) {
    let draft = set_draft(DRAFT.into(), None);
    api.send(&watch.id, key(SECOND), draft)
        .await
        .expect(SEND_FAILED);
    watch.drafted().await;
}

/// The session is idle again, and the result wakes it no more.
async fn cancel_stops_a_woken_run(api: &dyn SessionApi, cwd: &Path) {
    let (session, mut watch) = waking_run(api, cwd, None).await;
    let run = streaming_run(&mut watch).await;
    api.send(&watch.id, key(SECOND), cancel(CancelTarget::Run { run }))
        .await
        .expect(SEND_FAILED);
    let (cut, _) = watch.run_ended().await;
    assert!(
        matches!(
            cut,
            RunOutcome::Done {
                reason: DoneReason::Cancelled,
                ..
            }
        ),
        "{cut:?}"
    );
    api.send(&watch.id, key(THIRD), prompt_text(FOLLOW_UP))
        .await
        .expect(SEND_FAILED);
    let (outcome, _) = watch.run_ended().await;
    assert!(ended_on_its_own(&outcome), "{outcome:?}");
    let causes = [prompted(&[FIRST]), RunCause::Wake, prompted(&[THIRD])];
    assert_told_once(api, session, watch, &causes).await;
}
