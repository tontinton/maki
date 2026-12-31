use std::collections::{HashMap, HashSet};
use std::mem;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::app::tasks::{BackgroundMoves, TaskClock, TaskOutcome, TaskParent, tab_ending};
use crate::chat::{Chat, DONE_TEXT, history_to_display};
use crate::components::command::PROMPT_NEEDS;
use crate::components::input::{COMMAND_PREFIX, sent_text};
use crate::components::rewind_picker::{RewindEntry, drops_receipt};
use crate::components::{Action, BackgroundBadge, BackgroundOutcome};
use crate::text_buffer::Writers;
use maki_agent::agent::SessionExport;
use maki_agent::session::SessionHeader;
use maki_agent::{CompactRequest, SessionMailbox, TaskEnd, Transcript};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{PluginPermissions, PluginReach, SessionEndReason};
use maki_providers::{Message, Model, RequestOptions, TokenUsage, estimate_message_tokens};
use maki_storage::id::MakiId;
use maki_storage::sessions::{
    SessionClaim, SessionMeta, StoredMode, StoredSubagent, StoredWriters,
};

use crate::{AppSession, OpenSession};

use super::session_state::{SessionState, rules_to_stored, stored_to_rules};
use super::{App, MAIN_CHAT, Mode, PlanState, Sending, Status};

/// The shortest gap between two writes that carry only UI state.
const SOFT_SAVE_DELAY: Duration = Duration::from_millis(1000);

pub(super) const FORK_TITLE_PREFIX: &str = "fork of ";
pub(super) const FORK_EMPTY_MSG: &str = "Nothing to fork, the copy would be empty";
const FORK_FAILED_MSG: &str = "Fork failed";
const HELD_PROMPT_GAP: &str = "\n\n";

/// What `App::checkpoint` last handed to the writer: which session, how far
/// along it was, and when. The id is part of it because a session swapped into
/// the tab starts its revisions back at zero and would otherwise look older
/// than the stamp left by the one it replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Sent {
    pub id: MakiId,
    pub revision: u64,
    pub content_revision: u64,
    pub at: Instant,
}

/// Every user turn was sent by the user or by a plugin that could send a
/// prompt, and we do not keep which. So a turn that Enter would run rather
/// than send comes back as written by a nameless plugin holding only what a
/// prompt takes, see [`PROMPT_NEEDS`].
fn turn_writers(text: &str) -> Option<StoredWriters> {
    let sent = sent_text(text);
    let runs = sent.starts_with(COMMAND_PREFIX) || Sending::of(sent, false).runs();
    runs.then_some(StoredWriters::Agent)
}

/// Grants held by fewer than all of {writers} cannot be vouched for once
/// their names are gone, so only what a prompt takes is kept, and only when
/// each of them held it.
fn stored_writers(writers: &Writers) -> Option<StoredWriters> {
    if writers.is_empty() {
        return None;
    }
    let each_sends_prompts = writers
        .iter()
        .all(|writer| PROMPT_NEEDS.iter().all(|&perm| writer.is_allowed(perm)));
    Some(if each_sends_prompts {
        StoredWriters::Agent
    } else {
        StoredWriters::Unknown
    })
}

fn unknown_writer(writers: StoredWriters) -> PluginReach {
    let mut permissions = PluginPermissions::denied();
    for &perm in PROMPT_NEEDS {
        permissions.set(perm, writers == StoredWriters::Agent);
    }
    PluginReach::new(permissions)
}

/// The one content check. `App::checkpoint` saves a session only when this
/// holds, and the shutdown report asks the same question, so the report and the
/// disk never disagree. A draft, a queue or plan mode used to count too, and
/// every tab that had one showed up in the picker as another empty session.
pub(crate) fn session_has_content(session: &AppSession) -> bool {
    !session.messages().is_empty()
}

pub(super) fn tool_ids(message: &Message) -> Vec<String> {
    message
        .tool_uses()
        .map(|(id, _, _)| id.to_owned())
        .collect()
}

fn running_ids(chats: &[Chat]) -> Vec<String> {
    chats[MAIN_CHAT + 1..]
        .iter()
        .filter(|chat| !chat.is_finished())
        .flat_map(|chat| {
            let task = chat.task_id().map(|id| &**id);
            task.into_iter().chain(chat.tool_ids())
        })
        .map(str::to_owned)
        .collect()
}

/// Cuts the transcript right before `turn_index` and returns what is left of
/// `context_size`. Rewind and fork both go through here so they never disagree
/// about what a cut leaves behind.
fn truncate_to_turn(session: &mut AppSession, turn_index: usize, context_size: u32) -> u32 {
    // The live size came from the provider, so it also counts the system
    // prompt and the tool schemas, a baseline the estimator cannot see.
    // Subtract only what we drop, or the gauge collapses until the next
    // turn measures it again. An emptied history is a fresh session though,
    // baseline included.
    let baseline = context_size.saturating_sub(estimate_message_tokens(session.messages()));
    // A task that moved to the background counts as a plugin's too, but it
    // still goes with its call.
    let beside: Vec<String> = session
        .subagents()
        .iter()
        .filter(|sa| {
            let call = sa.parent_call.as_ref().unwrap_or(&sa.tool_use_id);
            sa.plugin.is_some() && !drops_receipt(session.messages(), turn_index, call)
        })
        .map(|sa| sa.tool_use_id.clone())
        .collect();
    session.truncate_messages(turn_index);
    session.prune_orphans(beside, tool_ids);
    let kept = estimate_message_tokens(session.messages());
    if kept == 0 { 0 } else { baseline + kept }
}

/// How each call in {messages} that moved to the background ended. A receipt
/// says a call moved and the notice that settled it how it ended. One
/// {pending} still waits on ends as the answer {queued_end} still holds for
/// it says, since the model reads that answer next. With none it is lost. A
/// receipt nothing else answered was cancelled: the model's `task_stop` took
/// its output.
fn moved_outcomes(
    messages: &[Message],
    pending: &[String],
    queued_end: impl Fn(&str) -> Option<TaskEnd>,
) -> Vec<(String, BackgroundOutcome)> {
    let mut outcomes = HashMap::new();
    for message in messages {
        if let Some(settled) = message.settles() {
            outcomes.insert(settled.task.as_str(), settled.end.into());
        }
        for id in &message.receipts {
            outcomes
                .entry(id.as_str())
                .or_insert(BackgroundOutcome::Cancelled);
        }
    }
    for id in pending {
        let end = queued_end(id).unwrap_or(TaskEnd::Lost);
        outcomes.insert(id, end.into());
    }
    outcomes
        .into_iter()
        .map(|(id, outcome)| (id.to_owned(), outcome))
        .collect()
}

impl OpenSession {
    /// For a session opened at process start. The terminal may have started
    /// this process with nobody watching, so the prompts still queued wait in
    /// the input box, after the draft, for someone to press Enter.
    pub fn hold_queued_prompts(&mut self) {
        let meta = &mut self.session.meta;
        if meta.queued_messages.is_empty() {
            return;
        }
        let queued = mem::take(&mut meta.queued_messages);
        let held: Vec<String> = meta
            .input_draft
            .take()
            .into_iter()
            .chain(queued)
            // An image sent alone has no text, and the queue stores only text.
            .filter(|text| !text.is_empty())
            .collect();
        if held.is_empty() {
            return;
        }
        // The gap at the end keeps what was typed while maki starts apart.
        let text = held.join(HELD_PROMPT_GAP) + HELD_PROMPT_GAP;
        meta.input_draft_writers = meta.input_draft_writers.or_else(|| turn_writers(&text));
        meta.input_draft = Some(text);
    }
}

impl App {
    /// Stricter than `session_has_content`. A draft or plan mode is not worth a
    /// file, but it is still worth keeping when the picker wants this tab for
    /// another session.
    pub(crate) fn is_blank(&self) -> bool {
        let session = &self.state.session;
        let meta = &session.meta;
        !session_has_content(session)
            && meta.input_draft.is_none()
            && meta.queued_messages.is_empty()
            && meta.mode == Some(StoredMode::Build)
            && self.shell.is_idle()
    }

    /// The event loop runs this once per frame per session. It syncs whatever
    /// the session mirrors from live state, then writes only if a mutator
    /// really changed something. No dirty flags and no per-event save calls,
    /// so there is nothing left to forget.
    pub(crate) fn checkpoint(&mut self) {
        self.checkpoint_with(SOFT_SAVE_DELAY);
    }

    /// A checkpoint for the paths that get no later frame, so a draft typed a
    /// keystroke ago still reaches disk: shutdown, and swapping the session out
    /// from under the tab.
    pub(crate) fn checkpoint_now(&mut self) {
        self.checkpoint_with(Duration::ZERO);
    }

    pub(super) fn checkpoint_with(&mut self, soft_delay: Duration) {
        self.sync_subagents();
        let snapshot = self.shared_history.as_ref().map(|h| h.load_full());
        let meta = self.build_meta();
        let chats = &self.chats;
        AppSession::checkpoint(
            &mut self.state.session,
            snapshot.as_deref(),
            meta,
            self.state.token_usage,
            tool_ids,
            || running_ids(chats),
        );

        if !session_has_content(&self.state.session) {
            // A rewind to the first prompt empties a session already on disk,
            // which the picker would otherwise still offer to resume.
            let id = self.state.session.id;
            if self.last_sent.take_if(|last| last.id == id).is_some() {
                self.storage_writer
                    .delete(id, Some(self.state.claim.clone()), |_| {});
            }
            return;
        }
        let session = &self.state.session;
        let sent = Sent {
            id: session.id,
            revision: session.revision(),
            content_revision: session.content_revision(),
            at: Instant::now(),
        };
        if let Some(last) = &self.last_sent
            && last.id == sent.id
        {
            if last.revision == sent.revision {
                return;
            }
            // Only UI state moved: a keystroke in the draft, the queue or a
            // session rule. Each one costs a meta record plus an fsync, so they
            // land at most once per `soft_delay`, which bounds what a crash
            // takes with it. Anything the agent produced skips the wait.
            if last.content_revision == sent.content_revision && last.at.elapsed() < soft_delay {
                return;
            }
        }

        self.storage_writer
            .send(Arc::clone(&self.state.session), self.state.claim.clone());
        self.last_sent = Some(sent);
    }

    /// Everything the session mirrors from live state, built field by field so
    /// a new `SessionMeta` field forces a decision here. Every frame calls it,
    /// so it stays cheap: an idle UI has an empty draft, queue and rule list,
    /// and an empty `Vec` does not allocate.
    fn build_meta(&self) -> SessionMeta {
        let state = &self.state;
        let (draft, writers) = self.main_draft();
        let has_draft = !draft.is_empty();
        SessionMeta {
            mode: Some(state.mode.into()),
            plan_path: state.plan.path().map(|p| p.to_string_lossy().into_owned()),
            plan_written: state.plan.is_ready(),
            session_rules: rules_to_stored(&self.permissions.session_rules_snapshot()),
            context_size: state.context_size,
            context_window: state.context_window,
            input_draft_writers: stored_writers(writers).filter(|_| has_draft),
            input_draft: has_draft.then_some(draft),
            queued_messages: if self.recoverable_queue.is_empty() {
                self.queue.text_messages()
            } else {
                self.recoverable_queue.clone()
            },
            thinking: Some(state.thinking_intent().into()),
            thinking_explicit: state.thinking_explicit,
            fast: state.fast_intent(),
            workflow: state.workflow,
            yolo: self.permissions.persisted_yolo(),
            pending_background: self.live_mailbox().map_or_else(
                || state.session.meta.pending_background.clone(),
                SessionMailbox::unsettled,
            ),
        }
    }

    /// Mirrors every subagent tab into the session meta. Walks `chats`, not
    /// `chat_index`: that one is a per-turn routing cache, and a finished
    /// task dropped from it must still come back on reload. Called only
    /// where the meta is read, every checkpoint and a rewind, so no
    /// transition has to remember it.
    fn sync_subagents(&mut self) {
        let subagents = self
            .chats
            .iter()
            // A part only mirrors its call, so it has nothing of its own to keep.
            .filter(|chat| chat.part_of().is_none())
            .filter_map(|chat| {
                Some(StoredSubagent {
                    tool_use_id: chat.task_id()?.to_string(),
                    name: chat.name.clone(),
                    model: chat.model_id.clone(),
                    thinking: chat.opts.map(|o| o.thinking.into()),
                    fast: chat.opts.is_some_and(|o| o.fast),
                    plugin: chat.plugin.clone(),
                    parent_call: chat.parent.as_ref().map(|parent| parent.call().to_string()),
                    cost: chat.cost,
                    started_at: chat.clock.as_ref().and_then(TaskClock::started_at),
                    ended_at: chat.clock.as_ref().and_then(TaskClock::ended_at),
                    error: chat.error_text().map(str::to_owned),
                })
            })
            .collect();
        self.state.session_mut().set_subagents(subagents);
    }

    pub(super) fn save_input_history(&self) {
        if let Err(e) = self.input_box.history().save() {
            tracing::warn!(error = %e, "input history save failed");
        }
    }

    /// Call only once `state.session` is final: the chats it builds are
    /// stamped with that session for life. A plugin task of that same session
    /// stays if it is still running: ending it here would leave a task shown
    /// as done that keeps streaming and that Esc can no longer reach.
    pub(super) fn reset_ui_chrome(&mut self) {
        let session = self.state.session.id;
        self.reset_ui_chrome_keeping(|chat| chat.is_live_plugin_task_of(session));
        self.shell.forget();
    }

    /// [`Self::reset_ui_chrome`] that keeps every task tab {keep} accepts, as
    /// it is. The main chat always goes.
    fn reset_ui_chrome_keeping(&mut self, keep: impl Fn(&Chat) -> bool) {
        // Brings the main draft back to the box before the chats holding it go.
        self.set_active_chat(MAIN_CHAT);
        self.chats
            .retain(|chat| chat.task_id().is_some() && keep(chat));
        let main = self.new_chat(None, "Main".into());
        self.chats.insert(MAIN_CHAT, main);
        self.active_chat = MAIN_CHAT;
        self.chat_index.clear();
        self.deleted_tasks.clear();
        self.status = Status::Idle;
        self.clear_exit_request();
        self.queue.clear();
        self.recoverable_queue.clear();
        self.close_all_overlays();
        self.status_bar.clear_flash();
        self.last_esc = None;
        self.last_quit = None;
        self.background_moves = BackgroundMoves::default();
        self.early_finals.clear();
        self.forget_untasked_parts();
        self.restoring = Arc::new(AtomicBool::new(false));
        self.plan_form.reset();
        // The draft this chrome belonged to is gone, and the Lua thread still
        // owes answers about it. Retiring them here is what keeps a handler
        // that comes back after a `/new`, a rewind or a tab switch from
        // implementing a plan in a session the user never picked in.
        self.plan_answers.abandon();
    }

    pub(crate) fn restore_display(&mut self) {
        let restoring = Arc::new(AtomicBool::new(true));
        self.restoring = restoring.clone();

        let display_msgs = history_to_display(
            self.state.session.messages(),
            self.state.session.tool_outputs(),
            &self.ui_config.tool_output_lines,
            self.ui_config.clock_format,
        );
        self.main_chat().load_messages(display_msgs);
        let cost = self.state.cost;
        let context_size = self.state.context_size;
        let main = self.main_chat();
        main.cost = cost;
        main.context_size = context_size;
        let meta = &self.state.session.meta;
        if let Some(draft) = meta.input_draft.clone() {
            let writers = meta.input_draft_writers;
            self.restore_input(&draft, writers);
        }

        self.chats[MAIN_CHAT].request_restores();

        // Read, not taken: the live chats below are the source `sync_subagents`
        // mirrors back, so emptying the session here would only make the next
        // checkpoint write the same list again.
        for sa in self.state.session.subagents().to_vec() {
            // A subagent reaches disk when it spawns but its transcript only
            // when it ends, so one without an entry here never got to finish:
            // leftovers from a kill mid-turn. It has nothing to show, and
            // restoring it would park a task no agent backs at the top of the
            // picker, running forever. The next checkpoint drops it for good.
            let Some(messages) = self.state.session.subagent_messages().get(&sa.tool_use_id) else {
                continue;
            };
            if self.chat_of_task(&sa.tool_use_id).is_ok() {
                continue;
            }
            let display = history_to_display(
                messages,
                self.state.session.tool_outputs(),
                &self.ui_config.tool_output_lines,
                self.ui_config.clock_format,
            );
            // Plugin tasks are never routed through `chat_index`.
            if sa.plugin.is_none() {
                self.chat_index
                    .insert(sa.tool_use_id.clone(), self.chats.len());
            }
            let mut chat = self.new_chat(Some(&sa.tool_use_id), sa.name);
            chat.plugin = sa.plugin;
            chat.parent = sa
                .parent_call
                .map(|call| TaskParent::Started(Arc::from(call)));
            chat.cost = sa.cost;
            chat.model_id = sa.model;
            chat.opts = sa.thinking.map(|thinking| RequestOptions {
                thinking: thinking.into(),
                fast: sa.fast,
                ..Default::default()
            });
            chat.load_messages(display);
            // The session file says how a task ended only when it failed. For
            // the rest a reload admits it does not know instead of guessing.
            match &sa.error {
                Some(error) => chat.mark_finished(TaskOutcome::Error, error),
                None => chat.mark_finished(TaskOutcome::Unknown, DONE_TEXT),
            }
            // After mark_finished, which would stop a still-running clock at
            // the reload instead of the task's end.
            chat.clock = TaskClock::from_unix(sa.started_at, sa.ended_at);
            // A subagent chat is only seen once opened, so its restores wait
            // for that instead of holding up the spinner.
            chat.defer_restores();
            self.chats.push(chat);
        }

        let eh = &self.lua_event_handle;
        if eh.is_disconnected() {
            self.restoring
                .store(false, std::sync::atomic::Ordering::Relaxed);
        } else {
            eh.send_restore_complete(restoring);
        }
    }

    /// The one funnel from a session's meta to the manager that enforces it,
    /// `App::new` included. A tab keeps one manager while sessions come and go
    /// under it, and a new tab forks the prototype the process started with, so
    /// whoever takes a session has to state its answer in full, rules and yolo
    /// both, or it runs on what the last one was granted. A session that stored
    /// no yolo falls back to `--yolo` and `always_yolo`.
    pub(super) fn apply_stored_permissions(&self, meta: &SessionMeta) {
        self.permissions
            .load_session_rules(stored_to_rules(&meta.session_rules));
        self.permissions.set_session_yolo(meta.yolo);
    }

    /// Resume at process start, or a stored session loaded, forked or handed
    /// over by `/reload` into a new tab: the agent was already spawned with
    /// this history, so no respawn follows and the restored queue must be
    /// flushed here.
    pub(crate) fn restore_resumed_session(&mut self) {
        self.restore_lost_background();
        self.restore_display();
        self.rebadge_moves();
        self.flush_restored_queue();
        for w in self.state.warnings.drain(..) {
            self.status_bar.flash(w);
        }
    }

    /// Receipts the stored session left unanswered come back as lost notices,
    /// so the model stops waiting for them. Only for a session installed from
    /// its stored copy: anywhere else the ids are this process's own. The
    /// mailbox skips ids it still tracks, such as those a `/reload` already
    /// reported lost when it shut the old Lua host down.
    pub(crate) fn restore_lost_background(&self) {
        if let Some(mailbox) = self.live_mailbox() {
            let session = &self.state.session;
            mailbox.restore_lost(&session.meta.pending_background, session.messages());
        }
    }

    /// A history read back from disk shows every receipt as a success, so
    /// each moved row and any tab it left get their ending back from the
    /// history they came from and the answers the mailbox still queues, see
    /// [`moved_outcomes`]. A `/reload` hands the mailbox over, so a result
    /// that came in before it is still there. Only the main chat's receipts
    /// are in the stored meta. A task still live here has no ending yet.
    fn rebadge_moves(&mut self) {
        let session = &self.state.session;
        let mailbox = self.live_mailbox();
        let queued_end = |id: &str| mailbox.and_then(|mailbox| mailbox.queued_end(id));
        let mut badges = Vec::new();
        for (idx, chat) in self.chats.iter().enumerate() {
            let (messages, pending) = if idx == MAIN_CHAT {
                (session.messages(), &session.meta.pending_background[..])
            } else {
                match chat
                    .task_id()
                    .and_then(|id| session.subagent_messages().get(&**id))
                {
                    Some(messages) => (&messages[..], &[][..]),
                    None => continue,
                }
            };
            badges.extend(
                moved_outcomes(messages, pending, queued_end)
                    .into_iter()
                    .map(|(id, outcome)| (idx, id, outcome)),
            );
        }
        for (idx, id, outcome) in badges {
            let outcome = match self.chat_of_task(&id) {
                Ok(tab) if !self.chats[tab].is_finished() => None,
                Ok(tab) => {
                    let (ending, text) = tab_ending(outcome);
                    self.chats[tab].mark_finished(ending, text);
                    Some(outcome)
                }
                Err(_) => Some(outcome),
            };
            let badge = BackgroundBadge {
                id: id.clone(),
                started_at: None,
                outcome,
            };
            self.chats[idx].set_tool_background(&id, badge);
        }
    }

    /// The mailbox of the session on screen. `None` until an agent serves it,
    /// which includes the gap between a session swap and its respawn, so no
    /// session reads another's receipts.
    pub(super) fn live_mailbox(&self) -> Option<&SessionMailbox> {
        self.mailbox
            .as_ref()
            .filter(|mailbox| mailbox.session_id() == self.state.session.id)
    }

    /// The UI shuts down. A run a result woke may be cut before it read that
    /// result, as it waits for MCP servers first, so a reloaded tab starts it
    /// again. One the user stopped is no longer streaming, and its results wait
    /// for his next prompt.
    pub(crate) fn give_back_wake(&self) {
        if self.status == Status::Streaming
            && let Some(mailbox) = self.live_mailbox()
        {
            mailbox.give_back_wake();
        }
    }

    /// Takes a plugin's compaction request, but only at quiescence: a live
    /// run claims it before its next request, and one taker wins.
    pub(crate) fn take_requested_compact(&self) -> Option<CompactRequest> {
        if !self.takes_wake() {
            return None;
        }
        self.live_mailbox()?.take_compact()
    }

    /// The one funnel for handing a history over. When the UI installs one the
    /// agent did not give it (rewind, load, new session), the mirror handle
    /// goes away in the same breath, so no later checkpoint can bring the
    /// agent's stale copy back. Only `respawn_agent` hands a live mirror in.
    fn install_local_history(&mut self) -> Vec<Message> {
        self.shared_history = None;
        self.state.session.messages().to_vec()
    }

    /// `/new` swaps a fresh session under this tab, `Ctrl-N` spawns a new tab
    /// that rebuilds its whole state from this meta, so both gestures keep
    /// exactly what is listed here. Written out field by field so a new
    /// `SessionMeta` field has to pick a side: settings that say how the user
    /// works ride along, anything a finished turn produced stays behind, or the
    /// new session writes over work it never did.
    pub(crate) fn blank_session(&self) -> OpenSession {
        let mut open = OpenSession::fresh(
            &self.state.model.spec(),
            &self.state.session.cwd,
            &self.storage,
        );
        open.session.meta = SessionMeta {
            mode: Some(self.state.mode.into()),
            thinking: Some(self.state.thinking_intent().into()),
            // The level arrives from the parent, so its provenance comes with
            // it. A switch in the new tab must not put a config entry over a
            // level the user picked one session over.
            thinking_explicit: self.state.thinking_explicit,
            fast: self.state.fast_intent(),
            workflow: self.state.workflow,
            plan_path: None,
            plan_written: false,
            session_rules: Vec::new(),
            context_size: 0,
            context_window: None,
            input_draft: None,
            input_draft_writers: None,
            queued_messages: Vec::new(),
            yolo: self.permissions.persisted_yolo(),
            pending_background: Vec::new(),
        };
        open
    }

    /// `maki.session.new` lays its document over [`Self::blank_session`], so
    /// a plugin's session starts where `Ctrl-N` would.
    pub(crate) fn session_from(&self, transcript: Transcript) -> Result<OpenSession, String> {
        let OpenSession { session, claim } = self.blank_session();
        let session = transcript
            .into_session(session)
            .map_err(|e| e.to_string())?;
        Ok(OpenSession { session, claim })
    }

    /// Settings come from live state rather than the session, because a
    /// plugin can change one and export in the same drain, before the next
    /// checkpoint syncs them. The agent's mirror runs ahead of what the tab
    /// last saved and is shared, not copied. A tab whose agent never started
    /// shares the session's own.
    pub(crate) fn export(&self) -> SessionExport {
        let state = &self.state;
        let session = &state.session;
        let header = SessionHeader {
            mode: Some(state.mode.into()),
            thinking: Some(state.thinking_intent().into()),
            fast: state.fast_intent(),
            usage: state.token_usage,
            context_size: state.context_size,
            ..SessionHeader::of(session)
        };
        match &self.shared_history {
            Some(mirror) => SessionExport::live(header, &mirror.load()),
            None => SessionExport {
                header,
                messages: Arc::clone(session.shared_messages()),
                frame: session.frame().cloned(),
            },
        }
    }

    pub(super) fn reset_session(&mut self) -> Vec<Action> {
        self.checkpoint_now();
        self.state.token_usage = TokenUsage::default();
        self.state.cost = None;
        self.state.context_size = 0;
        self.state.plan = PlanState::None;
        if self.state.mode == Mode::Plan {
            self.enter_plan();
        }
        // Fire before the swap. A handler cleaning up after the session
        // that just ended needs its id, and the stamp always reads
        // whichever session is current.
        self.fire_session_event(HostEvent::SessionReset {});
        self.lua_event_handle
            .end_session(self.state.session.id, SessionEndReason::Reset);
        // The fresh session takes this tab, so the retired id's plugin paints
        // go with it; the theme clears here, where the retired id is in hand.
        crate::theme::drop_session_layer(self.state.session.id);
        // Swapping the claim is what gives the old session back: the snapshot
        // `checkpoint_now` just queued holds its own clone until it lands.
        let OpenSession { session, claim } = self.blank_session();
        self.apply_stored_permissions(&session.meta);
        self.state.session = Arc::new(session);
        self.state.claim = claim;
        self.reset_ui_chrome();
        maki_otel::emit::session_started(
            maki_otel::emit::START_FRESH,
            Some(&self.state.session.id.to_string()),
        );
        vec![Action::RestartAgent(self.install_local_history())]
    }

    /// `/fork` copies the session under a fresh id. The event loop opens the
    /// copy as a session of its own and focuses it, so this one keeps running
    /// in the background, untouched.
    pub(super) fn fork_session(&mut self) -> Vec<Action> {
        self.fork_session_with(|_| {})
    }

    /// The rewind picker's fork. The copy stops right before the chosen prompt
    /// and keeps that prompt as its draft, so it feels like a rewind that left
    /// the original alone.
    pub(super) fn fork_to(&mut self, entry: RewindEntry) -> Vec<Action> {
        self.fork_session_with(|forked| {
            // A receipt the copy drops was never made there, so its id must
            // not come back as a lost notice.
            let mut pending = mem::take(&mut forked.meta.pending_background);
            pending.retain(|id| !drops_receipt(forked.messages(), entry.turn_index, id));
            forked.meta.pending_background = pending;
            // The agent restores its gauge from this, and the full size on a
            // short copy would auto compact it on its first prompt.
            let context_size = forked.meta.context_size;
            forked.meta.context_size = truncate_to_turn(forked, entry.turn_index, context_size);
            forked.meta.input_draft_writers = turn_writers(&entry.prompt_text);
            forked.meta.input_draft = Some(entry.prompt_text);
        })
    }

    fn fork_session_with(&mut self, adjust: impl FnOnce(&mut AppSession)) -> Vec<Action> {
        // The last frame's snapshot still has `/fork` in the input box, and it
        // can miss what the agent wrote since, so take a fresh one.
        self.checkpoint_now();
        let mut copy = AppSession::clone(&self.state.session);
        adjust(&mut copy);
        if !session_has_content(&copy) {
            self.status_bar.flash(FORK_EMPTY_MSG.into());
            return vec![];
        }
        let claim = SessionClaim::fresh(&self.storage);
        let mut session = match copy.fork(claim.id(), &self.state.session.cwd, &self.storage) {
            Ok(session) => session,
            Err(e) => {
                self.status_bar.flash(format!("{FORK_FAILED_MSG}: {e}"));
                return vec![];
            }
        };
        self.permissions
            .copy_saved_allows(self.state.session.id, session.id);
        // Without this a young session forks into "fork of New session".
        session.update_title_if_default(None);
        session.set_title(format!("{FORK_TITLE_PREFIX}{}", session.title));
        vec![Action::OpenFork(Box::new(OpenSession { session, claim }))]
    }

    /// Each running task, keyed by the call whose receipt a rewind would drop.
    fn background_task_names(&self) -> Vec<(Arc<str>, String)> {
        self.running_background_tasks()
            .filter_map(|chat| Some((Arc::clone(chat.receipt()?), chat.name.clone())))
            .collect()
    }

    pub(super) fn open_rewind_picker(&mut self) -> Vec<Action> {
        let running = self.background_task_names();
        match self
            .rewind_picker
            .open(self.state.session.messages(), &running)
        {
            Ok(()) => vec![],
            Err(msg) => {
                self.status_bar.flash(msg);
                vec![]
            }
        }
    }

    /// A task whose receipt the rewind drops is stopped first: its result
    /// would answer a call the model no longer made. The mailbox forgets
    /// every such receipt before that, so neither the result of a stop nor a
    /// notice still queued reaches the next run. Its late events find no tab
    /// to bring back. Every other task keeps its tab as it was, ending and
    /// all, and its receipt row in the rebuilt main chat keeps its badge.
    pub(super) fn rewind_to(&mut self, entry: RewindEntry) -> Vec<Action> {
        let messages = self.state.session.messages();
        if let Some(mailbox) = self.live_mailbox() {
            for id in mailbox.unsettled() {
                if drops_receipt(messages, entry.turn_index, &id) {
                    mailbox.forget(&id);
                }
            }
        }
        let dropped: HashSet<Arc<str>> = self
            .chats
            .iter()
            .filter(|chat| {
                chat.receipt()
                    .is_some_and(|call| drops_receipt(messages, entry.turn_index, call))
            })
            .filter_map(Chat::task_id)
            .cloned()
            .collect();
        let mut actions: Vec<Action> = dropped
            .iter()
            .filter_map(|id| self.stop_task(id).ok())
            .collect();
        let badges = self.chats[MAIN_CHAT].background_badges();
        let deleted = mem::take(&mut self.deleted_tasks);

        // The prune and the rebuild below read the meta.
        self.sync_subagents();
        let measured = self.state.context_size;
        let session = self.state.session_mut();
        let context_size = truncate_to_turn(session, entry.turn_index, measured);
        session.update_title_if_default(None);
        self.state.context_size = context_size;

        // A tool task still running belongs to a turn that is over.
        self.reset_ui_chrome_keeping(|chat| {
            chat.task_id().is_some_and(|id| !dropped.contains(id))
                && (chat.plugin.is_some() || chat.is_finished())
        });
        self.deleted_tasks = deleted;
        self.deleted_tasks
            .extend(dropped.iter().map(|id| id.to_string()));
        self.restore_display();
        for badge in badges {
            let id = badge.id.clone();
            self.chats[MAIN_CHAT].set_tool_background(&id, badge);
        }

        self.restore_input(&entry.prompt_text, turn_writers(&entry.prompt_text));

        actions.push(Action::RestartAgent(self.install_local_history()));
        actions
    }

    /// Puts back a draft from disk or a rewound turn. Its {writers} come back
    /// as one nameless plugin holding what was kept of their grants, see
    /// [`turn_writers`] for a turn.
    fn restore_input(&mut self, text: &str, writers: Option<StoredWriters>) {
        self.input_box.set_input(text);
        if let Some(writers) = writers {
            self.input_box.buffer.add_writer(&unknown_writer(writers));
        }
        self.input_box.buffer.move_to_end();
    }

    /// The event loop owns the policy and the providers, so it resolves the
    /// model and this only adopts it.
    pub(crate) fn apply_loaded_session(
        &mut self,
        open: OpenSession,
        model: &Model,
    ) -> Vec<Message> {
        let previous = self.state.session.id;
        self.checkpoint_now();
        self.apply_stored_permissions(&open.session.meta);
        self.state = SessionState::from_session(open, model, &self.storage, self.session_defaults);
        if previous != self.state.session.id {
            self.lua_event_handle
                .end_session(previous, SessionEndReason::Load);
            crate::theme::drop_session_layer(previous);
        }
        for w in self.state.warnings.drain(..) {
            self.status_bar.flash(w);
        }
        self.reset_ui_chrome();
        self.restore_display();
        self.rebadge_moves();

        self.install_local_history()
    }
}

#[cfg(test)]
mod tests {
    use crate::app::tests::test_app;
    use crate::app::{App, FAST_OFF_MSG, FAST_PENDING_MSG};
    use crate::components::command::ParsedCommand;
    use crate::theme;
    use maki_agent::types::InlineStyle;
    use maki_agent::{SpanColor, SpanStyle};
    use maki_providers::model::FastSupport;
    use test_case::test_case;

    /// `/new` trades the tab's session id for a fresh one; the retired id's
    /// plugin paints must go with it, so the fresh session starts clean
    /// instead of showing a dead session's colours.
    #[test]
    fn a_reset_drops_the_retired_sessions_theme_layer() {
        let _lock = theme::theme_test_lock();
        theme::clear_all_style_overrides_for_test();
        theme::set(
            theme::load_by_name(theme::BUNDLED_THEMES[0].name)
                .expect("the bundled default theme must parse"),
        );
        let mut app = test_app();
        let old = app.state.session.id;
        theme::set_style_override(
            old,
            "reset_test",
            "separator",
            Some(SpanStyle::Inline(InlineStyle {
                fg: Some(SpanColor::Rgb((1, 2, 3))),
                ..Default::default()
            })),
        )
        .unwrap();
        assert!(theme::current().separator.is_some());

        let actions = app.reset_session();

        assert!(matches!(
            &actions[..],
            [crate::components::Action::RestartAgent(_)]
        ));
        assert_ne!(app.state.session.id, old);
        assert_eq!(
            theme::current().separator,
            None,
            "the retired id's paint died with it"
        );

        // The loop syncs the theme's focused session after the respawn; a
        // paint in the fresh session must show without a tab switch.
        crate::theme::focus_layer(app.state.session.id);
        theme::set_style_override(
            app.state.session.id,
            "reset_test",
            "separator",
            Some(SpanStyle::Inline(InlineStyle {
                fg: Some(SpanColor::Rgb((4, 5, 6))),
                ..Default::default()
            })),
        )
        .unwrap();
        assert_eq!(
            theme::current().separator.map(|s| s.fg),
            Some(Some(ratatui::style::Color::Rgb(4, 5, 6)))
        );
    }

    fn pending_app() -> App {
        let mut app = test_app();
        app.state.model.supports_fast_override = Some(FastSupport::Pending);
        app
    }

    /// A `/fast` typed before the model list lands has to outlive the snapshot
    /// a new session inherits, otherwise the answer arrives and the wish is
    /// already gone.
    #[test_case(false ; "kept")]
    #[test_case(true ; "cancelled")]
    fn pending_fast_survives_snapshot_until_discovery_answers(cancel: bool) {
        let mut app = pending_app();
        app.set_fast(true).unwrap();
        if cancel {
            app.set_fast(false).unwrap();
        }
        assert!(!app.state.fast);
        assert_eq!(app.state.pending_fast, !cancel);
        assert_eq!(app.build_meta().fast, !cancel);
        assert_eq!(app.blank_session().session.meta.fast, !cancel);

        let mut model = app.state.model.clone();
        model.supports_fast_override = Some(FastSupport::Supported);
        app.state.update_model(&model);
        assert_eq!(app.state.fast, !cancel);
        assert!(!app.state.pending_fast);
        assert_eq!(app.build_meta().fast, !cancel);
    }

    #[test]
    fn fast_command_flashes_pending_while_discovery_runs() {
        let mut app = pending_app();
        for expected in [FAST_PENDING_MSG, FAST_OFF_MSG] {
            app.execute_command(
                ParsedCommand {
                    name: "/fast".into(),
                    args: String::new(),
                    bang: false,
                },
                0,
            );
            assert_eq!(app.status_bar.flash_text(), Some(expected));
            assert!(!app.state.fast);
        }
        assert!(!app.state.pending_fast);
    }
}
