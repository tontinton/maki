use std::collections::HashSet;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use crate::agent::{Kept, Resync};
use crate::app::plugin_picker::PluginPicker;
use crate::app::tasks::BackgroundMoves;
use crate::chat::Chat;
use crate::components::Action;
use crate::components::command::PROMPT_NEEDS;
use crate::components::host_forms::HostForms;
use crate::components::input::{COMMAND_PREFIX, sent_text};
use crate::components::rewind_picker::{RewindEntry, RunningTask, drops_receipt};
use crate::components::usage_modal::total;
use crate::text_buffer::Writers;
use maki_agent::session::tool_use_ids;
use maki_agent::{SessionMailbox, cut_size, owe_cut_answers};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{PluginPermissions, PluginReach, SessionEndReason};
use maki_protocol::{
    CommandKey, CommittedMessage, Cursor, CursorSide, DraftWriters, PlanFile, SessionView,
    StartConfig,
};
use maki_providers::{Message, Model};
use maki_server::last_cut;
use maki_server::persist::{
    Draft, Recorder, hold_queued_prompts, rules_from_stored, unnamed_tasks,
};
use maki_storage::id::MakiId;
use maki_storage::sessions::{
    DEFAULT_TITLE, SessionClaim, SessionMeta, StoredTokenUsage, StoredWriters,
};

use crate::{AppSession, OpenSession, TabLeft};

pub(crate) use maki_server::persist::session_has_content;

#[cfg(test)]
use super::agent_events;
use super::elsewhere::start_config;
use super::session_state::SessionState;
use super::{App, MAIN_CHAT, Mode, PendingRewind, PlanState, Sending, Status};

pub(super) const FORK_EMPTY_MSG: &str = "Nothing to fork, the copy would be empty";
const FORK_FAILED_MSG: &str = "Fork failed";
const REWIND_PENDING_MSG: &str = "A rewind is still on its way";

/// Every user turn was sent by the user or by a plugin that could send a
/// prompt, and we do not keep which. So a turn that Enter would run rather
/// than send comes back as written by a nameless plugin holding only what a
/// prompt takes, see [`PROMPT_NEEDS`].
pub(super) fn turn_writers(text: &str) -> Option<StoredWriters> {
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

/// Cuts a copy back to its first `keep` messages, with the state only the cut ones
/// held. Nothing runs in a fork.
fn cut_copy(copy: &mut AppSession, keep: usize) {
    let messages = Arc::clone(copy.shared_messages());
    if keep >= messages.len() {
        return;
    }
    let (kept, cut) = messages.split_at(keep);
    let meta = &mut copy.meta;
    // A receipt the copy drops was never made there, so its id must not come back
    // as a lost notice.
    meta.pending_background
        .retain(|id| !drops_receipt(messages.iter(), keep, id));
    // A receipt it keeps loses the answer that came after the cut.
    owe_cut_answers(meta, kept, cut);
    // The agent restores its gauge from this, and the full size on a short copy would
    // auto compact it on its first prompt.
    meta.context_size = cut_size(&messages, keep, meta.context_size);
    let unnamed = unnamed_tasks(copy, &HashSet::new());
    copy.truncate_messages(keep);
    copy.prune_orphans(unnamed, tool_use_ids);
}

pub(super) fn messages_of(
    transcript: &[CommittedMessage],
) -> impl Iterator<Item = &Message> + Clone {
    transcript.iter().map(|told| &*told.message)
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

impl OpenSession {
    /// For a session opened from its file. Its last process may have been a host that was
    /// stopped long ago, and the terminal may have started this one with nobody watching.
    /// So the prompts still queued wait in the input box, after the draft, for someone to
    /// press Enter.
    pub fn hold_queued_prompts(&mut self) {
        hold_queued_prompts(&mut self.session.meta);
    }
}

impl App {
    /// As the list of sessions has it. The host names a session by its first prompt.
    pub(crate) fn title(&self) -> &str {
        self.view.title.as_deref().unwrap_or(DEFAULT_TITLE)
    }

    /// Whether somebody may come back for the session.
    pub(crate) fn has_content(&self) -> bool {
        !self.view.root.transcript.is_empty()
    }

    /// Stricter than [`Self::has_content`]. A draft or plan mode is not worth a
    /// file, but it is still worth keeping when the picker wants this tab for
    /// another session.
    pub(crate) fn is_blank(&self) -> bool {
        !self.has_content()
            && self.main_draft().0.is_empty()
            && self.queue.text_messages().is_empty()
            && self.recoverable_queue.is_empty()
            && self.state.mode == Mode::Build
            && self.has_idle_shells()
    }

    /// The host has the session from here on, and `saved` is how it stores it.
    pub(crate) fn show_saved(&mut self, saved: Recorder) {
        self.saved = saved;
        #[cfg(test)]
        {
            self.alone.is_hosted = true;
            self.refresh();
            // A test can put a tab on a session it did not open.
            self.state.id = self.state.session.id;
        }
    }

    /// What the session spent, subagents included, as its host told last.
    pub(crate) fn spent(&self) -> StoredTokenUsage {
        total(&self.view.spend)
    }

    /// Tells the host what only the tab knows, right before the tab lets go of the
    /// session. The host stores it at once and may still work on it for a while.
    pub(crate) fn leave(&mut self) {
        self.sync_host_now();
        let mut leaving = self.queue.leave_session();
        // A `/reload` can cut the run of a wake before it read the results, and before the
        // tab heard of it. Only once the host takes nothing more, or it could claim the wake
        // again.
        if let Some(mailbox) = self.live_mailbox() {
            mailbox.give_back_wake();
        }
        leaving.draft = Some(self.kept().draft);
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
            }),
        }
    }

    /// What opens the tab again in the next UI of the process.
    pub(crate) fn tab_left(&self) -> TabLeft {
        TabLeft {
            id: self.state.id,
            cwd: self.state.cwd.clone(),
            config: StartConfig {
                // One that only `--yolo` or the config gave is no setting of this session.
                yolo: self.permissions.persisted_yolo(),
                ..start_config(self.session_config())
            },
            draft: self.kept().draft,
        }
    }

    /// Names the session, which every reader sees at once. The host then tells it to all. It
    /// does so itself for `/rename`.
    #[cfg(test)]
    pub(crate) fn set_title(&mut self, title: String) {
        self.saved.rename(title.clone());
        self.refresh();
        self.queue.set_title(title);
    }

    /// The folder, which every reader sees at once as well.
    pub(super) fn set_cwd(&mut self, cwd: PathBuf) {
        self.saved.move_to(cwd.to_string_lossy().into_owned());
        self.state.cwd.clone_from(&cwd);
        self.queue.set_cwd(cwd);
    }

    /// A tab that opens after this can recall what was typed in this one.
    pub(crate) fn save_input_history(&self) {
        if let Err(e) = self.input_box.history().save() {
            tracing::warn!(error = %e, "input history save failed");
        }
    }

    /// Call only once `state.id` is final: the chats it builds are
    /// stamped with that session for life. A plugin task of that same session
    /// stays if it is still running: ending it here would leave a task shown
    /// as done that keeps streaming and that Esc can no longer reach.
    pub(super) fn reset_ui_chrome(&mut self) {
        let session = self.state.id;
        self.reset_ui_chrome_keeping(|chat| chat.is_live_plugin_task_of(session));
        self.close_all_overlays();
        // Its host is left, and tells no more of what that session asked.
        self.host_forms = HostForms::default();
        self.queue.clear();
        self.sent_lines.clear();
    }

    /// [`Self::reset_ui_chrome`] that keeps the queue, the overlays and every task
    /// tab {keep} accepts, as it is. The main chat always goes.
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
        self.status_bar.clear_flash();
        self.last_esc = None;
        self.last_quit = None;
        self.background_moves = BackgroundMoves::default();
        self.plan_form.reset();
        // The draft this chrome belonged to is gone, and the Lua thread still
        // owes answers about it. Retiring them here is what keeps a handler
        // that comes back after a `/new`, a rewind or a tab switch from
        // implementing a plan in a session the user never picked in.
        self.plan_answers.abandon();
    }

    /// Draws a session as the host of this process opened it, ahead of the first frame.
    pub(crate) fn show_opened(&mut self, told: Resync) {
        self.resync(Resync {
            attached: false,
            ..told
        });
        // The host measures the context only with the next turn.
        self.set_context_size(MAIN_CHAT, self.state.context_size);
        self.restore_draft();
    }

    /// Puts what the host kept of the box back into it.
    pub(super) fn restore_draft(&mut self) {
        let draft = self.view.draft.clone();
        if draft.is_empty() {
            return;
        }
        let writers = self.view.draft_writers.as_ref();
        let writers = writers.map(|writers| match writers {
            DraftWriters::Agent => StoredWriters::Agent,
            DraftWriters::Unvouched => StoredWriters::Unknown,
        });
        self.restore_input(&draft, writers);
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
            .load_session_rules(rules_from_stored(&meta.session_rules));
        self.permissions.set_session_yolo(meta.yolo);
    }

    /// Whether the session a tab starts on has something to bring back. One without a
    /// message still has what waited in it, a draft or prompts no run took.
    pub(crate) fn has_something_to_restore(&self) -> bool {
        self.has_content() || !self.view.draft.is_empty() || !self.stored_queue().is_empty()
    }

    /// Resume at process start or after a `/reload`, or a stored session loaded
    /// or forked into a new tab: the agent was already spawned with this
    /// history, so no attach follows and the restored queue must be flushed
    /// here. Its host drew the rest, see [`Self::show_opened`].
    pub(crate) fn restore_resumed_session(&mut self) {
        #[cfg(test)]
        self.open_alone();
        self.flush_restored_queue();
        for w in self.state.warnings.drain(..) {
            self.status_bar.flash(w);
        }
    }

    /// The mailbox of the session on screen. `None` until an agent serves it,
    /// which includes the gap between a session swap and its attach, so no
    /// session reads another's receipts.
    pub(super) fn live_mailbox(&self) -> Option<&SessionMailbox> {
        self.mailbox
            .as_ref()
            .filter(|mailbox| mailbox.session_id() == self.state.id)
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
        self.state.id
    }

    /// The one funnel for swapping a session in that the host does not serve
    /// yet (a load, a new session): the old one's mirror goes away in the
    /// same breath. Only [`TabSession::attach`](crate::agent::TabSession::attach)
    /// hands a live mirror in.
    fn drop_live_history(&mut self) {
        self.start_view();
        self.shared_history = None;
        self.pending_rewind = None;
    }

    /// The fold of the session just swapped in starts here.
    pub(super) fn start_view(&mut self) {
        self.view = SessionView::default();
        self.host_windows.leave(&mut self.float_mgr);
        self.plugin_picker = PluginPicker::default();
        #[cfg(test)]
        {
            self.projection = agent_events::projection();
        }
        self.root_cut = false;
        self.is_deleted = false;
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
            &self.state.cwd.to_string_lossy(),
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
            forgotten_tasks: Vec::new(),
        };
        open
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
        let open = self.blank_session();
        self.take_permissions(&open.session.meta);
        self.state.id = open.session.id;
        #[cfg(test)]
        {
            self.state.session = Arc::new(open.session.clone());
        }
        self.reset_ui_chrome();
        maki_otel::emit::session_started(
            maki_otel::emit::START_FRESH,
            Some(&self.state.id.to_string()),
        );
        self.drop_live_history();
        vec![Action::NewSession(Box::new(open))]
    }

    /// `/fork` copies the session under a fresh id. The event loop opens the
    /// copy as a session of its own and focuses it, so this one keeps running
    /// in the background, untouched. A call that still runs stays here, or the
    /// copy's model would read that its result is lost.
    pub(super) fn fork_session(&mut self) -> Vec<Action> {
        let Some(copy) = self.copy_of_session() else {
            return vec![];
        };
        let keep = last_cut(copy.messages(), |message| message);
        self.fork_at(copy, keep, None)
    }

    /// The rewind picker's fork. The copy stops right before the chosen prompt
    /// and keeps that prompt as its draft, so it feels like a rewind that left
    /// the original alone.
    pub(crate) fn fork_to(&mut self, entry: RewindEntry) -> Vec<Action> {
        if self.elsewhere.is_some() {
            return self.fork_elsewhere(Some(entry));
        }
        let Some(copy) = self.copy_of_session() else {
            return vec![];
        };
        self.fork_at(copy, entry.turn_index, Some(entry.prompt_text))
    }

    fn fork_at(&mut self, mut copy: AppSession, keep: usize, draft: Option<String>) -> Vec<Action> {
        cut_copy(&mut copy, keep);
        if !session_has_content(&copy) {
            self.status_bar.flash(FORK_EMPTY_MSG.into());
            return vec![];
        }
        let claim = SessionClaim::fresh(&self.storage);
        let cwd = self.state.cwd.to_string_lossy();
        let mut session = match copy.fork(claim.id(), &cwd, &self.storage) {
            Ok(session) => session,
            Err(e) => {
                self.status_bar.flash(format!("{FORK_FAILED_MSG}: {e}"));
                return vec![];
            }
        };
        session.meta.input_draft_writers = draft.as_deref().and_then(turn_writers);
        session.meta.input_draft = draft;
        vec![Action::OpenFork(Box::new(OpenSession {
            session,
            claim,
            is_on_disk: false,
        }))]
    }

    /// The session as it is right now, for a fork. The host may have yet to hear what
    /// the tab shows. `None` between a swap and its attach, when nobody can ask for one.
    fn copy_of_session(&mut self) -> Option<AppSession> {
        #[cfg(test)]
        self.refresh();
        self.saved.save_now();
        let mut copy = self.saved.session().map(Arc::unwrap_or_clone)?;
        let state = &self.state;
        let plan = self.kept().plan;
        let meta = SessionMeta {
            mode: Some(state.mode.into()),
            plan_written: plan.as_ref().is_some_and(|plan| plan.shown),
            plan_path: plan.map(|plan| plan.path.to_string_lossy().into_owned()),
            context_window: state.context_window,
            thinking: Some(state.thinking_intent().into()),
            thinking_explicit: state.thinking_explicit,
            fast: state.fast_intent(),
            workflow: state.workflow,
            ..copy.meta.clone()
        };
        copy.set_meta(meta);
        copy.set_model(state.model.spec());
        Some(copy)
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
        let running = self.tasks_a_rewind_may_stop();
        let messages = messages_of(&self.view.root.transcript);
        match self.rewind_picker.open(messages, &running) {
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
        let messages = messages_of(&self.view.root.transcript);
        let mut cut = cut_calls(messages, entry.turn_index);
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

    /// Where the host cuts to keep everything before the message at `index`.
    pub(super) fn cursor_before(&self, index: usize) -> Option<Cursor> {
        let told = self.view.root.transcript.get(index)?;
        Some(Cursor {
            message: told.id.clone(),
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

        self.reset_ui_chrome_keeping(stays);
        // The cut can come long after the user asked for it. What opened meanwhile and
        // waits for an answer is not about it, and nobody would ask again.
        self.close_overlays(|overlay| !overlay.is_prompting());
        self.deleted_tasks = deleted;
        self.deleted_tasks
            .extend(dropped.iter().map(|id| id.to_string()));
        self.resend_cut();
        if self.queue.awaits_run() {
            self.status = Status::Streaming;
        }
        self.set_context_size(MAIN_CHAT, context_size);
        self.show_spend();
        self.redraw();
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
    /// model and this only adopts it. Returns the session for the host to take over.
    pub(crate) fn apply_loaded_session(
        &mut self,
        mut open: OpenSession,
        model: &Model,
    ) -> OpenSession {
        self.leave();
        self.saved = Recorder::default();
        if open.session.id != self.state.id {
            self.end_for_plugins(SessionEndReason::Load);
        }
        self.take_permissions(&open.session.meta);
        self.state = SessionState::from_session(&mut open.session, model, &self.storage);
        for w in self.state.warnings.drain(..) {
            self.status_bar.flash(w);
        }
        self.reset_ui_chrome();
        self.drop_live_history();
        #[cfg(test)]
        self.open_alone();
        open
    }
}

#[cfg(test)]
mod tests {
    use crate::app::tests::{test_app, test_permissions};
    use crate::app::{App, FAST_OFF_MSG, FAST_PENDING_MSG, Mode};
    use crate::components::command::ParsedCommand;
    use maki_protocol::{ConfigChange, Mode as SessionMode};
    use maki_providers::model::FastSupport;
    use test_case::test_case;

    const LEVEL: &str = "high";
    const NOT_ITS_OWN: &str = "a yolo of this run of maki is no setting of the session";

    /// A blank tab has no file, so after a `/reload` this is all it comes back from. A yolo
    /// of `--yolo` must not get into the file with the first prompt.
    #[test]
    fn a_tab_leaves_the_settings_that_are_its_own() {
        let (mut picky, mut plain) = (test_app(), test_app());
        let level = Some(LEVEL.to_owned());
        picky.change(ConfigChange::Yolo { on: true });
        picky.change(ConfigChange::Workflow { on: true });
        picky.change(ConfigChange::Thinking { thinking: level });
        picky.set_mode(Mode::Plan);
        plain.permissions = test_permissions(true);

        let (picky, plain) = (picky.tab_left().config, plain.tab_left().config);

        assert_eq!((picky.yolo, picky.workflow), (Some(true), Some(true)));
        assert_eq!(picky.thinking.as_deref(), Some(LEVEL));
        let plan = picky.mode;
        assert!(matches!(plan, Some(SessionMode::Plan { path: Some(_) })));
        assert_eq!(plain.yolo, None, "{NOT_ITS_OWN}");
        assert_eq!((plain.workflow, plain.thinking), (Some(false), None));
        assert_eq!(plain.mode, Some(SessionMode::Build));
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
        assert_eq!(app.state.pending_fast(), !cancel);
        assert_eq!(app.session_config().fast, !cancel);
        assert_eq!(app.blank_session().session.meta.fast, !cancel);

        let mut model = app.state.model.clone();
        model.supports_fast_override = Some(FastSupport::Supported);
        app.state.update_model(&model);
        assert_eq!(app.state.fast, !cancel);
        assert!(!app.state.pending_fast());
        assert_eq!(app.session_config().fast, !cancel);
    }

    #[test]
    fn fast_command_flashes_pending_while_discovery_runs() {
        let mut app = pending_app();
        for expected in [FAST_PENDING_MSG, FAST_OFF_MSG] {
            app.execute_command(ParsedCommand {
                name: "/fast".into(),
                args: String::new(),
                bang: false,
            });
            assert_eq!(app.status_bar.flash_text(), Some(expected));
            assert!(!app.state.fast);
        }
        assert!(!app.state.pending_fast());
    }
}
