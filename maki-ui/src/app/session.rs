use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::agent::Kept;
use crate::app::tasks::{BackgroundMoves, TaskClock, TaskOutcome, TaskParent, tab_ending};
use crate::chat::{Chat, DONE_TEXT, history_to_display};
use crate::components::command::PROMPT_NEEDS;
use crate::components::input::{COMMAND_PREFIX, sent_text};
use crate::components::rewind_picker::{RewindEntry, RunningTask, drops_receipt};
use crate::components::{Action, BackgroundBadge, BackgroundOutcome};
use crate::text_buffer::Writers;
use maki_agent::agent::SessionExport;
use maki_agent::session::{SessionHeader, tool_use_ids};
use maki_agent::{CompactRequest, SessionMailbox, TaskEnd, Transcript, cut_size, owe_cut_answers};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{PluginPermissions, PluginReach, SessionEndReason};
use maki_protocol::{CommandKey, Cursor, CursorSide, MessageId, PlanFile, SessionView};
use maki_providers::{Message, Model, RequestOptions};
use maki_server::persist::{Asked, Draft, Recorder, unnamed_tasks};
use maki_server::stored_message_id;
use maki_storage::id::MakiId;
use maki_storage::sessions::{SessionClaim, SessionMeta, StoredWriters};

use crate::{AppSession, Claimed, OpenSession};

pub(crate) use maki_server::persist::session_has_content;

#[cfg(test)]
use super::agent_events;
use super::agent_events::Tapped;
use super::session_events::own_cost;
use super::session_state::{SessionState, stored_to_rules};
use super::{App, MAIN_CHAT, Mode, PendingRewind, PlanState, Sending, Status};

pub(super) const FORK_TITLE_PREFIX: &str = "fork of ";
pub(super) const FORK_EMPTY_MSG: &str = "Nothing to fork, the copy would be empty";
const FORK_FAILED_MSG: &str = "Fork failed";
const REWIND_PENDING_MSG: &str = "A rewind is still on its way";
const HELD_PROMPT_GAP: &str = "\n\n";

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

/// Cuts the transcript of a fork right before `turn_index`, with the state only
/// the cut turns held. Nothing runs in a fork.
fn truncate_to_turn(session: &mut AppSession, turn_index: usize) {
    let unnamed = unnamed_tasks(session, &HashSet::new());
    session.truncate_messages(turn_index);
    session.prune_orphans(unnamed, tool_use_ids);
}

/// The calls that go when only the first `keep` of `messages` stay. With none of
/// them left nobody knows of a call any more that only a notice still names, since
/// a summary took the call itself.
pub(super) fn cut_calls<'a>(
    messages: impl Iterator<Item = &'a Message> + Clone,
    keep: usize,
) -> HashSet<String> {
    let kept: HashSet<String> = messages.clone().take(keep).flat_map(tool_use_ids).collect();
    let cut = messages.clone().skip(keep).flat_map(tool_use_ids);
    let mut cut: HashSet<String> = cut.filter(|call| !kept.contains(call)).collect();
    if keep == 0 {
        cut.extend(messages.filter_map(|it| Some(it.settles()?.task.clone())));
    }
    cut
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
        !session_has_content(&self.state.session)
            && self.main_draft().0.is_empty()
            && self.queue.text_messages().is_empty()
            && self.recoverable_queue.is_empty()
            && self.state.mode == Mode::Build
            && self.shell.is_idle()
    }

    /// The host has the session from here on, and `saved` is how it stores it. It
    /// settled what no build had priced yet.
    pub(crate) fn show_saved(&mut self, saved: Recorder) {
        self.saved = saved;
        #[cfg(test)]
        {
            self.alone.is_hosted = true;
        }
        self.refresh();
        self.show_spend();
    }

    /// Takes over what the host stored since. It stores what an event says before it
    /// tells of it, so a tab that hears of one finds it here.
    pub(crate) fn refresh(&mut self) {
        #[cfg(test)]
        self.keep_alone();
        self.retell();
        if let Some(session) = self.saved.session() {
            self.state.session = session;
        }
    }

    /// Tells the host what only the tab knows, right before the tab lets go of the
    /// session. The host stores it at once and may still work on it for a while.
    pub(crate) fn leave(&mut self) {
        let is_cut = self.in_turn();
        self.sync_host_now();
        let mut leaving = self.queue.leave_session();
        // A `/reload` can cut the run of a wake before it read the results. Only once the
        // host takes nothing more, or it could claim the wake again.
        if is_cut && let Some(mailbox) = self.live_mailbox() {
            mailbox.give_back_wake();
        }
        let Kept { draft, asked, .. } = self.kept();
        leaving.draft = Some(draft);
        leaving.asked = Some(asked);
        // Of a session whose agent died, whose queue the panel has no more.
        leaving
            .waiting
            .extend(self.recoverable_queue.iter().cloned());
        // The host may never get to some, or its agent died before.
        leaving.forgotten = self.deleted_tasks.iter().cloned().collect();
        self.saved.leave(leaving);
    }

    /// What of it the host cannot know unless the tab says so.
    pub(crate) fn kept(&self) -> Kept {
        let state = &self.state;
        let (draft, writers) = self.main_draft();
        Kept {
            draft: Draft {
                writers: stored_writers(writers).filter(|_| !draft.is_empty()),
                text: draft,
            },
            plan: state.plan.path().map(|path| PlanFile {
                path: path.to_path_buf(),
                shown: state.plan.is_ready(),
                content: None,
            }),
            asked: Asked {
                thinking: state.thinking_intent().into(),
                thinking_explicit: state.thinking_explicit,
                fast: state.fast_intent(),
            },
        }
    }

    /// The user names the session, which every reader sees at once. The host then
    /// tells it to all.
    pub(crate) fn set_title(&mut self, title: String) {
        self.saved.rename(title.clone());
        self.refresh();
        self.queue.set_title(title);
    }

    /// The same for the folder.
    pub(super) fn set_cwd(&mut self, cwd: PathBuf) {
        self.saved.move_to(cwd.to_string_lossy().into_owned());
        self.refresh();
        self.queue.set_cwd(cwd);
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
        self.queue.clear();
        self.shell.forget();
    }

    /// [`Self::reset_ui_chrome`] that keeps the queue and every task tab
    /// {keep} accepts, as it is. The main chat always goes.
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
        self.retry_info = None;
        self.clear_exit_request();
        self.recoverable_queue.clear();
        self.close_all_overlays();
        self.status_bar.clear_flash();
        self.last_esc = None;
        self.last_quit = None;
        self.background_moves = BackgroundMoves::default();
        self.restoring = Arc::new(AtomicBool::new(false));
        self.plan_form.reset();
        // The draft this chrome belonged to is gone, and the Lua thread still
        // owes answers about it. Retiring them here is what keeps a handler
        // that comes back after a `/new`, a rewind or a tab switch from
        // implementing a plan in a session the user never picked in.
        self.plan_answers.abandon();
    }

    pub(crate) fn restore_display(&mut self) {
        let display_msgs = history_to_display(
            self.state.session.messages(),
            self.state.session.tool_outputs(),
            &self.ui_config.tool_output_lines,
            self.ui_config.clock_format,
        );
        self.main_chat().load_messages(display_msgs);
        let subagents = self.state.session.subagents().iter();
        let cost = own_cost(self.state.cost, subagents.map(|subagent| subagent.cost));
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

        for sa in self.state.session.subagents().to_vec() {
            // A subagent reaches disk when it spawns but its transcript only
            // when it ends, so one without an entry here never got to finish:
            // leftovers from a kill mid-turn. It has nothing to show, and
            // restoring it would park a task no agent backs at the top of the
            // picker, running forever.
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
        self.await_restores();
    }

    /// The tab reads as busy until the plugins restored the rows it asked for.
    fn await_restores(&mut self) {
        let restoring = Arc::new(AtomicBool::new(true));
        self.restoring = restoring.clone();
        let eh = &self.lua_event_handle;
        if eh.is_disconnected() {
            self.restoring
                .store(false, std::sync::atomic::Ordering::Relaxed);
        } else {
            eh.send_restore_complete(restoring);
        }
    }

    /// A session gets a manager of its own as it takes the tab. The one before may
    /// still be at a call, which goes on under its own rules, and its file keeps
    /// them.
    fn take_permissions(&mut self, meta: &SessionMeta) {
        self.permissions = Arc::new(self.permissions.fork());
        self.apply_stored_permissions(meta);
    }

    /// The one funnel from a session's meta to the manager that enforces it,
    /// `App::new` included. The manager is a fork of the one of the session before,
    /// or for a new tab of the prototype the process started with, so whoever takes
    /// a session has to state its answer in full, rules and yolo both, or it runs on
    /// what the last one was granted. A session that stored no yolo falls back to
    /// `--yolo` and `always_yolo`.
    pub(super) fn apply_stored_permissions(&self, meta: &SessionMeta) {
        self.permissions
            .load_session_rules(stored_to_rules(&meta.session_rules));
        self.permissions.set_session_yolo(meta.yolo);
    }

    /// Whether the session a tab starts on has something to bring back. One without a
    /// message still has what waited in it, a draft or prompts no run took.
    pub(crate) fn has_something_to_restore(&self) -> bool {
        let session = &self.state.session;
        session_has_content(session)
            || session.meta.input_draft.is_some()
            || !session.meta.queued_messages.is_empty()
    }

    /// Resume at process start, or a stored session loaded, forked or handed
    /// over by `/reload` into a new tab: the agent was already spawned with
    /// this history, so no attach follows and the restored queue must be
    /// flushed here.
    pub(crate) fn restore_resumed_session(&mut self) {
        self.restore_display();
        self.rebadge_moves();
        self.flush_restored_queue();
        for w in self.state.warnings.drain(..) {
            self.status_bar.flash(w);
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
    /// which includes the gap between a session swap and its attach, so no
    /// session reads another's receipts.
    pub(super) fn live_mailbox(&self) -> Option<&SessionMailbox> {
        self.mailbox
            .as_ref()
            .filter(|mailbox| mailbox.session_id() == self.state.session.id)
    }

    /// Takes a plugin's compaction request, but only at quiescence: a live
    /// run claims it before its next request, and one taker wins.
    pub(crate) fn take_requested_compact(&self) -> Option<CompactRequest> {
        if !self.takes_wake() {
            return None;
        }
        self.live_mailbox()?.take_compact()
    }

    /// The session ends for plugins, ahead of its agent, which goes on until the host
    /// stopped it. For before a swap, since a handler that cleans up after the session
    /// needs its id.
    pub(crate) fn end_for_plugins(&mut self, reason: SessionEndReason) {
        let ended = self.silence_plugins();
        if reason == SessionEndReason::Reset {
            self.fire_session_event(HostEvent::SessionReset {});
        }
        self.lua_event_handle.end_session(ended, reason);
    }

    /// Nothing fires for the session any more. Returns it, for its `SessionEnd`, which has
    /// to be the last that plugins hear.
    pub(crate) fn silence_plugins(&mut self) -> MakiId {
        mem::take(&mut self.plugins).silence();
        self.state.session.id
    }

    /// The one funnel for swapping a session in that the host does not serve
    /// yet (a load, a new session): the old one's mirror goes away in the
    /// same breath. Only [`TabSession::attach`](crate::agent::TabSession::attach)
    /// hands a live mirror in.
    fn drop_live_history(&mut self) {
        self.start_view();
        self.shared_history = None;
        self.pending_rewind = None;
        self.unforgotten.clear();
    }

    /// The fold of the session just swapped in starts here.
    pub(super) fn start_view(&mut self) {
        self.view = SessionView::default();
        #[cfg(test)]
        {
            self.projection = agent_events::projection();
        }
        self.root_cut = false;
        self.tapped = Tapped::default();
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
        let OpenSession {
            session,
            claim,
            is_on_disk,
        } = self.blank_session();
        let session = transcript
            .into_session(session)
            .map_err(|e| e.to_string())?;
        Ok(OpenSession {
            session,
            claim,
            is_on_disk,
        })
    }

    /// Settings come from live state rather than the session, because a
    /// plugin can change one and export in the same drain, before the host
    /// hears of it. The agent's mirror runs ahead of what the host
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
        self.leave();
        self.saved = Recorder::default();
        self.state.context_size = 0;
        self.state.plan = PlanState::None;
        if self.state.mode == Mode::Plan {
            self.enter_plan();
        }
        self.end_for_plugins(SessionEndReason::Reset);
        let (session, claimed) = self.blank_session().split();
        self.take_permissions(&session.meta);
        self.state.session = Arc::new(session);
        self.show_spend();
        self.reset_ui_chrome();
        maki_otel::emit::session_started(
            maki_otel::emit::START_FRESH,
            Some(&self.state.session.id.to_string()),
        );
        self.drop_live_history();
        vec![Action::NewSession(claimed)]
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
    pub(crate) fn fork_to(&mut self, entry: RewindEntry) -> Vec<Action> {
        if self.elsewhere.is_some() {
            return self.fork_elsewhere(Some(entry));
        }
        self.fork_session_with(|forked| {
            // A receipt the copy drops was never made there, so its id must
            // not come back as a lost notice.
            let mut pending = mem::take(&mut forked.meta.pending_background);
            pending.retain(|id| !drops_receipt(forked.messages(), entry.turn_index, id));
            forked.meta.pending_background = pending;
            // A receipt it keeps loses the answer that came after the cut.
            let messages = Arc::clone(forked.shared_messages());
            let (kept, cut) = messages.split_at(entry.turn_index.min(messages.len()));
            owe_cut_answers(&mut forked.meta, kept, cut);
            // The agent restores its gauge from this, and the full size on a
            // short copy would auto compact it on its first prompt.
            let context_size = cut_size(
                forked.messages(),
                entry.turn_index,
                forked.meta.context_size,
            );
            truncate_to_turn(forked, entry.turn_index);
            forked.meta.context_size = context_size;
            forked.meta.input_draft_writers = turn_writers(&entry.prompt_text);
            forked.meta.input_draft = Some(entry.prompt_text);
        })
    }

    fn fork_session_with(&mut self, adjust: impl FnOnce(&mut AppSession)) -> Vec<Action> {
        let mut copy = self.copy_of_session();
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
        // Without this a young session forks into "fork of New session".
        session.update_title_if_default(None);
        session.set_title(format!("{FORK_TITLE_PREFIX}{}", session.title));
        vec![Action::OpenFork(Box::new(OpenSession {
            session,
            claim,
            is_on_disk: false,
        }))]
    }

    /// The session as it is right now, for a fork. The host may have yet to hear what
    /// the tab shows, and still has the draft `/fork`.
    fn copy_of_session(&mut self) -> AppSession {
        self.refresh();
        self.saved.save_now();
        self.refresh();
        let mut copy = AppSession::clone(&self.state.session);
        let state = &self.state;
        let Kept { draft, plan, asked } = self.kept();
        let mut meta = SessionMeta {
            mode: Some(state.mode.into()),
            plan_written: plan.as_ref().is_some_and(|plan| plan.shown),
            plan_path: plan.map(|plan| plan.path.to_string_lossy().into_owned()),
            context_window: state.context_window,
            thinking: Some(asked.thinking),
            thinking_explicit: asked.thinking_explicit,
            fast: asked.fast,
            workflow: state.workflow,
            ..copy.meta.clone()
        };
        draft.store(&mut meta);
        copy.set_meta(meta);
        copy.set_model(state.model.spec());
        copy
    }

    fn tasks_a_rewind_may_stop(&self) -> Vec<RunningTask> {
        let calls = self.every_call();
        let tasks = self.running_background_tasks().filter_map(|chat| {
            let call = Arc::clone(chat.receipt()?);
            Some(RunningTask {
                is_of_chat: calls.contains(&*call),
                name: chat.name.clone(),
                call,
            })
        });
        tasks.collect()
    }

    pub(super) fn open_rewind_picker(&mut self) -> Vec<Action> {
        self.refresh();
        let running = self.tasks_a_rewind_may_stop();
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

    /// Asks the host to cut the session it serves before the prompt `entry`
    /// names, a run still open too. The tab changes nothing until the host
    /// says it cut, see [`Self::rewound`], so a rewind it refused or skipped
    /// leaves the tab as it was.
    pub(crate) fn rewind_to(&mut self, entry: RewindEntry) -> Vec<Action> {
        if self.pending_rewind.is_some() {
            self.status_bar.flash(REWIND_PENDING_MSG.into());
            return vec![];
        }
        let Some(cursor) = self.cursor_before(entry.turn_index) else {
            return vec![];
        };
        let through = self.queue_run();
        self.least_run = through + 1;
        let mut cut = cut_calls(self.state.session.messages().iter(), entry.turn_index);
        if entry.turn_index == 0 {
            cut.extend(self.every_call());
        }
        self.pending_rewind = Some(PendingRewind {
            cut,
            entry,
            cursor: cursor.clone(),
            key: None,
            resynced: false,
            through,
        });
        vec![Action::Rewind(cursor)]
    }

    /// Where the host cuts to keep everything before the message at
    /// `index`. A message stored before ids were kept goes by the name the
    /// host gives it.
    pub(super) fn cursor_before(&self, index: usize) -> Option<Cursor> {
        let session = &self.state.session;
        let id = stored_message_id(session.messages(), session.id, index)?;
        Some(Cursor {
            message: MessageId(id),
            side: CursorSide::Before,
        })
    }

    /// The host cut the session as [`Self::rewind_to`] asked, and every
    /// client heard of it, so the tab draws what is left, which measures
    /// `context_size`.
    ///
    /// A task whose receipt the rewind drops is stopped: its result
    /// would answer a call the model no longer made, and the agent waits for it no
    /// more. Its late events find no tab
    /// to bring back. Every other task keeps its tab as it was, ending and
    /// all, and its receipt row in the rebuilt main chat keeps its badge. A rewind
    /// that keeps nothing drops every call, see [`Self::every_call`].
    ///
    /// A prompt sent since the tab asked runs after the cut, so it stays. The host's
    /// copy of the session may have its turn already, and the tab yet has to hear of
    /// it, so the rows come from what the tab was told.
    pub(crate) fn rewound(&mut self, context_size: u32) -> Vec<Action> {
        let Some(PendingRewind {
            entry,
            through,
            cut,
            ..
        }) = self.pending_rewind.take()
        else {
            // The tab settled it by a fold that another client had cut first.
            // What ran since went with this cut.
            self.redraw();
            return vec![];
        };
        let is_dropped = |chat: &&Chat| chat.receipt().is_some_and(|call| cut.contains(&**call));
        let dropped = self.chats.iter().filter(is_dropped);
        let dropped: HashSet<Arc<str>> = dropped.filter_map(Chat::task_id).cloned().collect();
        let actions: Vec<Action> = dropped
            .iter()
            .filter_map(|id| self.stop_task(id).ok())
            .collect();
        let badges = self.chats[MAIN_CHAT].background_badges();
        let deleted = mem::take(&mut self.deleted_tasks);

        // A tool task still running belongs to a turn that is over.
        let stays = |chat: &Chat| {
            chat.task_id().is_some_and(|id| !dropped.contains(id))
                && (chat.plugin.is_some() || chat.is_finished())
        };
        self.leave_run(through);
        self.queue.leave(through);

        let cost = self.main_chat().cost;
        self.reset_ui_chrome_keeping(stays);
        self.deleted_tasks = deleted;
        self.deleted_tasks
            .extend(dropped.iter().map(|id| id.to_string()));
        self.resend_cut();
        if self.queue.awaits_run() {
            self.status = Status::Streaming;
        }
        self.refresh();
        self.set_context_size(MAIN_CHAT, context_size);
        self.main_chat().cost = cost;
        self.redraw();
        self.await_restores();
        for badge in badges {
            let id = badge.id.clone();
            self.chats[MAIN_CHAT].set_tool_background(&id, badge);
        }

        self.restore_input(&entry.prompt_text, turn_writers(&entry.prompt_text));
        actions
    }

    /// Every call of the chat the tab knows of, for a rewind that keeps nothing, not
    /// even the summary that took some of them. A session a plugin runs beside the
    /// chat answers to no call, and stays. Read as the user asks: by the time the tab
    /// hears of the cut, a prompt behind it may have moved calls of its own.
    fn every_call(&self) -> HashSet<String> {
        let mailbox = self.live_mailbox();
        let owed = mailbox.map(SessionMailbox::unsettled);
        let mut calls: HashSet<String> = owed.unwrap_or_default().into_iter().collect();
        calls.extend(self.view.root.calls.keys().map(|call| call.0.clone()));
        let of_a_call = self.chats.iter().filter(|chat| {
            chat.called_in.is_none()
                && (chat.plugin.is_none() || chat.parent.is_some() || chat.backs_moved_call)
        });
        let of_a_call = of_a_call.filter_map(Chat::receipt);
        calls.extend(of_a_call.map(|call| call.to_string()));
        calls
    }

    /// The host refused the rewind, or the agent skipped it, so nothing was
    /// cut and the tab stays as it was.
    pub(crate) fn rewind_skipped(&mut self, message: String) {
        self.pending_rewind = None;
        self.queue.take_resend();
        self.flash(message);
    }

    /// See [`HostUpdate::RewindLost`](crate::agent::HostUpdate::RewindLost).
    pub(crate) fn rewind_lost(&mut self, key: &CommandKey, message: String) {
        self.settle_rewind(Some(key));
        let asked = self.pending_rewind.as_ref();
        if asked.is_some_and(|asked| asked.key.as_ref() == Some(key)) {
            self.rewind_skipped(message);
        }
    }

    /// Puts back a draft from disk or a rewound turn. Its {writers} come back
    /// as one nameless plugin holding what was kept of their grants, see
    /// [`turn_writers`] for a turn.
    pub(super) fn restore_input(&mut self, text: &str, writers: Option<StoredWriters>) {
        self.input_box.set_input(text);
        if let Some(writers) = writers {
            self.input_box.buffer.add_writer(&unknown_writer(writers));
        }
        self.input_box.buffer.move_to_end();
    }

    /// The event loop owns the policy and the providers, so it resolves the
    /// model and this only adopts it. Returns what the host needs to take the
    /// session over.
    pub(crate) fn apply_loaded_session(&mut self, open: OpenSession, model: &Model) -> Claimed {
        let (session, claimed) = open.split();
        self.leave();
        self.saved = Recorder::default();
        if session.id != self.state.session.id {
            self.end_for_plugins(SessionEndReason::Load);
        }
        self.take_permissions(&session.meta);
        self.state =
            SessionState::from_session(session, model, &self.storage, self.session_defaults);
        for w in self.state.warnings.drain(..) {
            self.status_bar.flash(w);
        }
        self.reset_ui_chrome();
        self.restore_display();
        self.rebadge_moves();

        self.drop_live_history();
        claimed
    }
}

#[cfg(test)]
mod tests {
    use crate::app::tests::test_app;
    use crate::app::{App, FAST_OFF_MSG, FAST_PENDING_MSG};
    use crate::components::command::ParsedCommand;
    use maki_providers::model::FastSupport;
    use test_case::test_case;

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
        assert_eq!(app.kept().asked.fast, !cancel);
        assert_eq!(app.blank_session().session.meta.fast, !cancel);

        let mut model = app.state.model.clone();
        model.supports_fast_override = Some(FastSupport::Supported);
        app.state.update_model(&model);
        assert_eq!(app.state.fast, !cancel);
        assert!(!app.state.pending_fast);
        assert_eq!(app.kept().asked.fast, !cancel);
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
