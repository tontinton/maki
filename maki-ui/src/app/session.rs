use std::collections::HashSet;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use crate::agent::told_draft;
use crate::app::tasks::BackgroundMoves;
use crate::chat::Chat;
use crate::components::command::PROMPT_NEEDS;
use crate::components::input::{COMMAND_PREFIX, Draft as InputDraft, sent_text};
use crate::components::rewind_picker::{RewindEntry, RunningTask};
use crate::components::usage_modal::total;
use crate::components::{Action, BackgroundBadge};
use crate::text_buffer::Writers;
use maki_agent::session::tool_use_ids;
use maki_lua::{PluginPermissions, PluginReach};
use maki_protocol::{
    BackgroundMode, CommandKey, CommittedMessage, Cursor, CursorSide, Draft, ExcludedTools,
    Mode as SessionMode, OpenSession, PermissionRule, Policy, QuestionMode, RuleEffect, RuleLayer,
    SessionConfig, SessionId, StartConfig, last_cut,
};
use maki_providers::Message;
use maki_storage::sessions::{DEFAULT_TITLE, StoredTokenUsage, StoredWriters};

use crate::TabLeft;

use super::plan_form::Implement;
use super::{App, MAIN_CHAT, Mode, PendingRewind, Sending, Status};

pub(super) const FORK_EMPTY_MSG: &str = "Nothing to fork, the copy would be empty";
const REWIND_PENDING_MSG: &str = "A rewind is still on its way";
pub(super) const PROMPT_WAITS_MSG: &str = "A prompt still waits to run, stop it ahead of a rewind";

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

pub(super) fn unknown_writer(writers: StoredWriters) -> PluginReach {
    let mut permissions = PluginPermissions::denied();
    for &perm in PROMPT_NEEDS {
        permissions.set(perm, writers == StoredWriters::Agent);
    }
    PluginReach::new(permissions)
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

/// What a tab opens a session with. A result starts a run by itself, also once everybody
/// left.
pub fn policy() -> Policy {
    Policy {
        background: BackgroundMode::Wake,
        questions: QuestionMode::Ask,
        tools: ExcludedTools::default(),
    }
}

/// To open a session on the settings another one has. A level nobody picked follows the config
/// of the host there too.
fn start_config(told: SessionConfig) -> StartConfig {
    StartConfig {
        model: Some(told.model),
        mode: Some(told.mode),
        thinking: told.thinking.filter(|_| told.thinking_picked),
        fast: Some(told.fast),
        workflow: Some(told.workflow),
        yolo: Some(told.yolo),
        context_window: told.context_window,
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
            && self.queue.tab.text_messages(&self.view).is_empty()
            && self.recoverable_queue.is_empty()
            && self.state.mode() == Mode::Build
            && self.has_idle_shells()
    }

    /// What the session spent, subagents included, as its host told last.
    pub(crate) fn spent(&self) -> StoredTokenUsage {
        total(&self.view.spend)
    }

    /// Tells the host what only the tab knows, right before the tab lets go of the
    /// session. The host stores it at once and may still work on it for a while.
    pub(crate) fn leave(&mut self) {
        self.gather_drafts();
        self.sync_host_now();
        // What is queued stays that of the session.
        self.queue.tab.close();
    }

    /// The box, which the host cannot know unless the tab says it.
    pub(crate) fn draft(&self) -> Draft {
        let (text, writers) = self.main_draft();
        Draft {
            writers: stored_writers(writers).filter(|_| !text.is_empty()),
            text,
        }
    }

    /// What opens the tab again in the next UI of the process, or on the next host of a session
    /// whose host ended.
    pub(crate) fn tab_left(&self) -> TabLeft {
        TabLeft {
            id: self.state.id,
            cwd: self.state.cwd.clone(),
            config: self.own_config(),
            draft: self.draft(),
            input: None,
            has_messages: self.has_content(),
            is_worth_a_return: self.has_content() || self.is_working(),
        }
    }

    /// The settings a session takes along that starts from this one. The rules stay behind,
    /// so a yolo does too if one of them is a deny. Only the host knows of that, so none goes
    /// along before the tab heard its rules.
    pub(super) fn own_config(&self) -> StartConfig {
        let is_own_deny = |rule: &PermissionRule| {
            rule.layer == RuleLayer::Session && rule.effect == RuleEffect::Deny
        };
        let told = self.view.permission_rules.as_ref();
        let may_deny = told.is_none_or(|told| told.rules.iter().any(is_own_deny));
        // One that only `--yolo` or the config gave is no setting of this session.
        StartConfig {
            yolo: self.state.own_yolo.filter(|on| !(*on && may_deny)),
            ..start_config(self.state.config.clone())
        }
    }

    pub(super) fn new_session(&mut self) -> Vec<Action> {
        if let Some(why) = self.cannot_open() {
            self.flash(why.into());
            return vec![];
        }
        vec![self.open_next(|cwd, config| OpenSession::New {
            id: None,
            cwd,
            policy: policy(),
            config,
            mcp_servers: Vec::new(),
        })]
    }

    /// `/new` for the user's answer to a plan, which goes ahead of all he types meanwhile.
    pub(super) fn start_over_with(&mut self, first: Implement) -> Vec<Action> {
        // The host left plan mode, but its answer can be here ahead of its settings.
        self.state.config.mode = SessionMode::Build;
        let actions = self.new_session();
        if actions.is_empty() {
            self.keep_draft(&first.prompt);
        } else {
            self.first = Some(first);
        }
        actions
    }

    /// A copy of all that is on screen. With `entry` it stops right before that prompt and
    /// has it as its draft.
    pub(crate) fn fork_session(&mut self, entry: Option<RewindEntry>) -> Vec<Action> {
        if let Some(why) = self.cannot_open() {
            self.flash(why.into());
            return vec![];
        }
        let at = match &entry {
            // Another client may have cut the prompt while the picker was open.
            Some(entry) if entry.turn_index > 0 => self.cursor_before(entry.turn_index),
            Some(_) => None,
            None => self.cursor_behind_all(),
        };
        let Some(at) = at else {
            self.flash(FORK_EMPTY_MSG.into());
            return vec![];
        };
        let source = SessionId(self.state.id.to_string());
        let mut action = self.open_next(|_, config| OpenSession::Fork {
            source,
            id: None,
            cwd: None,
            at: Some(at),
            policy: policy(),
            config,
            mcp_servers: Vec::new(),
        });
        if let Action::OpenElsewhere { draft, .. } = &mut action {
            *draft = entry.map(|entry| entry.prompt_text);
        }
        vec![action]
    }

    /// Another session of the same host, on the settings of this one.
    fn open_next(&self, request: impl FnOnce(PathBuf, StartConfig) -> OpenSession) -> Action {
        let mut config = self.own_config();
        if let Some(SessionMode::Plan { path }) = &mut config.mode {
            // It gets a file of its own.
            *path = None;
        }
        Action::OpenElsewhere {
            request: Box::new(request(self.state.cwd.clone(), config)),
            draft: None,
        }
    }

    /// The folder, which the tab shows at once.
    pub(super) fn set_cwd(&mut self, cwd: PathBuf) {
        self.state.cwd.clone_from(&cwd);
        self.queue.tab.set_cwd(cwd);
    }

    /// A tab that opens after this can recall what was typed in this one.
    pub(crate) fn save_input_history(&self) {
        if let Err(e) = self.input_box.history().save() {
            tracing::warn!(error = %e, "input history save failed");
        }
    }

    /// Keeps the queue, the overlays and every task tab {keep} accepts, as it is. The main
    /// chat always goes.
    pub(super) fn reset_ui_chrome_keeping(&mut self, keep: impl Fn(&Chat) -> bool) {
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
        // that comes back after a rewind from implementing a plan the user never
        // picked there.
        self.plan_answers.abandon();
    }

    /// Puts what the host kept of the box back into it. A host elsewhere may have written it
    /// itself, or had it of another client, so a command in there is not one the user typed. He
    /// types those again that only he may run, and all else goes out as always.
    pub(super) fn restore_draft(&mut self) {
        let Draft { text, writers } = told_draft(&self.view);
        let is_command = sent_text(&text).starts_with(COMMAND_PREFIX);
        let is_from_afar = self.own_host.is_none() && is_command;
        let writers = writers.or(is_from_afar.then_some(StoredWriters::Agent));
        if !text.is_empty() {
            self.restore_input(&text, writers);
        }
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
    ///
    /// A run could take a prompt that waits right before the cut and lose it to that, so none
    /// may. Esc stops what waits before it opens the picker, but a command of a plugin can send
    /// one while that is open.
    pub(crate) fn rewind_to(&mut self, entry: RewindEntry) -> Vec<Action> {
        if self.pending_rewind.is_some() {
            self.status_bar.flash(REWIND_PENDING_MSG.into());
            return vec![];
        }
        if self.queue.tab.awaits_run(&self.view) {
            self.status_bar.flash(PROMPT_WAITS_MSG.into());
            return vec![];
        }
        let Some(cursor) = self.cursor_before(entry.turn_index) else {
            return vec![];
        };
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
            is_taken: false,
            is_resynced: false,
            on_screen: self.queue.on_screen(),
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

    /// Behind all that is on screen and a copy can have, which a call that still runs is not.
    /// `None` if that is nothing.
    pub(super) fn cursor_behind_all(&self) -> Option<Cursor> {
        let transcript = &self.view.root.transcript;
        let keep = last_cut(transcript, |told| &*told.message);
        let last = transcript.get(keep.checked_sub(1)?)?;
        Some(Cursor {
            message: last.id.clone(),
            side: CursorSide::After,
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
            on_screen,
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
        self.root_cut = true;
        self.queue.rewound(&on_screen);

        self.reset_ui_chrome_keeping(stays);
        // The cut can come long after the user asked for it. What opened meanwhile and
        // waits for an answer is not about it, and nobody would ask again.
        self.close_overlays(|overlay| !overlay.is_prompting());
        self.deleted_tasks = deleted;
        self.deleted_tasks
            .extend(dropped.iter().map(|id| id.to_string()));
        if self.queue.tab.awaits_run(&self.view) {
            self.status = Status::Streaming;
        }
        self.set_context_size(MAIN_CHAT, context_size);
        self.show_spend();
        self.redraw_cut(badges);
        self.box_rewound(entry.prompt_text);
        actions
    }

    /// What a cut left of the main chat, with the `badges` it had. The fold knows nothing of
    /// a task that the user stopped here.
    pub(super) fn redraw_cut(&mut self, badges: Vec<BackgroundBadge>) {
        self.redraw();
        for badge in badges {
            let id = badge.id.clone();
            self.chats[MAIN_CHAT].set_tool_background(&id, badge);
        }
    }

    /// The box has the rewound `prompt`, and behind it what stood there. That was never sent, so
    /// nothing else has it.
    fn box_rewound(&mut self, prompt: String) {
        let mut typed = self.input_box.swap_draft(InputDraft::default());
        self.restore_input(&prompt, turn_writers(&prompt));
        if typed.text.trim().is_empty() || typed.text == self.rewound_prompt {
            typed.text.clear();
        }
        self.add_below(typed, Self::hold);
        self.rewound_prompt = prompt;
    }

    /// Every call of the chat the tab knows of, for a rewind that keeps nothing, not
    /// even the summary that took some of them. A session a plugin runs beside the
    /// chat answers to no call, and stays. Read as the user asks: by the time the tab
    /// hears of the cut, a prompt behind it may have moved calls of its own.
    fn every_call(&self) -> HashSet<String> {
        let told = self.view.root.calls.keys();
        let mut calls: HashSet<String> = told.map(|call| call.0.clone()).collect();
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
        self.flash(message);
    }

    /// The host took the rewind `key`. Its word of the cut follows, unless a catch-up
    /// swallowed it.
    pub(crate) fn rewind_taken(&mut self, key: &CommandKey) {
        let asked = self.pending_rewind.as_mut();
        if let Some(asked) = asked.filter(|asked| asked.key.as_ref() == Some(key)) {
            asked.is_taken = true;
            self.settle_rewind();
        }
    }

    /// The rewind `key` never got to the host, or its answer got lost. Then only what the tab
    /// was told since says whether that cut.
    pub(crate) fn rewind_lost(&mut self, key: &CommandKey, message: String) {
        self.rewind_taken(key);
        let asked = self.pending_rewind.as_ref();
        if asked.is_some_and(|asked| asked.key.as_ref() == Some(key)) {
            self.rewind_skipped(message);
        }
    }

    /// Puts back a draft from disk or a rewound turn. Its {writers} come back
    /// as one nameless plugin holding what was kept of their grants, see
    /// [`turn_writers`] for a turn.
    pub(crate) fn restore_input(&mut self, text: &str, writers: Option<StoredWriters>) {
        self.input_box.set_input(text);
        if let Some(writers) = writers {
            self.input_box.buffer.add_writer(&unknown_writer(writers));
        }
        self.input_box.buffer.move_to_end();
    }
}

#[cfg(test)]
mod tests {
    use crate::app::tests::{plugin_writes, test_app};
    use crate::app::{App, FAST_OFF_MSG, FAST_PENDING_MSG, Mode, Msg};
    use crate::components::Action;
    use crate::components::command::ParsedCommand;
    use crossterm::event::KeyCode;
    use maki_protocol::{
        ConfigChange, Mode as SessionMode, OpenSession, PermissionRule, PermissionRules,
        RuleEffect, RuleLayer,
    };
    use maki_providers::model::FastSupport;
    use test_case::test_case;

    const LEVEL: &str = "high";
    const CAP: u32 = 50_000;
    const TOOL: &str = "bash";
    const NO_REQUEST: &str = "/new asks the host for one session";
    const NOT_ITS_OWN: &str = "a yolo of this run of maki is no setting of the session";

    fn drafted_from_afar(app: &mut App, draft: &str) {
        app.view.draft = draft.into();
        app.restore_draft();
    }

    /// Enter on what stands in the box of a tab on another host.
    fn enter_on(write: fn(&mut App, &str), text: &str) -> (App, Vec<Action>) {
        let mut app = test_app();
        app.own_host = None;
        write(&mut app, text);
        let actions = app.update(Msg::Key(KeyCode::Enter.into()));
        (app, actions)
    }

    /// Somebody who wants him to run it, like a hostile host or another client of the session,
    /// needs no more than that he presses Enter.
    #[test_case("/terminal", true ; "a_shell")]
    #[test_case(" /term", true ; "the_start_of_a_name")]
    #[test_case("/trust", true ; "trust")]
    #[test_case("/yolo", true ; "yolo")]
    #[test_case("/permissions", true ; "permissions")]
    #[test_case("say hi", false ; "a_prompt")]
    fn a_draft_from_afar_runs_no_command_of_the_user(draft: &str, stays: bool) {
        let (app, actions) = enter_on(drafted_from_afar, draft);
        assert_eq!(app.input_box.buffer.value() == draft, stays);
        assert_eq!(actions.is_empty(), stays);
    }

    /// A plugin may run `/login`, which only opens a picker on the host of this process.
    #[test_case(drafted_from_afar ; "a_host")]
    #[test_case(plugin_writes ; "a_plugin")]
    fn nobody_else_has_him_sign_in_there(write: fn(&mut App, &str)) {
        let (_, actions) = enter_on(write, "/login");
        assert!(actions.is_empty());
    }

    /// Its host told `rules`.
    fn hear_rules(app: &mut App, rules: Vec<PermissionRule>) {
        app.view.permission_rules = Some(PermissionRules {
            rules,
            project_read_only: false,
            error: None,
        });
    }

    fn new_sessions_yolo(app: &mut App) -> Option<bool> {
        let actions = app.new_session();
        let [Action::OpenElsewhere { request, .. }] = &actions[..] else {
            panic!("{NO_REQUEST}");
        };
        let OpenSession::New { config, .. } = request.as_ref() else {
            panic!("{NO_REQUEST}");
        };
        config.yolo
    }

    /// A blank tab has no file, so after a `/reload` this is all it comes back from. A yolo
    /// of `--yolo` must not get into the file with the first prompt.
    #[test]
    fn a_tab_leaves_the_settings_that_are_its_own() {
        let (mut picky, mut plain) = (test_app(), test_app());
        let level = Some(LEVEL.to_owned());
        picky.change(ConfigChange::Yolo { on: true });
        picky.change(ConfigChange::Workflow { on: true });
        picky.change(ConfigChange::Thinking { thinking: level });
        picky.change(ConfigChange::ContextWindow { tokens: Some(CAP) });
        picky.set_mode(Mode::Plan);
        plain.state.config.yolo = true;
        for app in [&mut picky, &mut plain] {
            hear_rules(app, Vec::new());
        }

        let (picky, plain) = (picky.tab_left().config, plain.tab_left().config);

        assert_eq!((picky.yolo, picky.workflow), (Some(true), Some(true)));
        assert_eq!(
            (picky.context_window, plain.context_window),
            (Some(CAP), None)
        );
        assert_eq!(picky.thinking.as_deref(), Some(LEVEL));
        let plan = picky.mode;
        assert!(matches!(plan, Some(SessionMode::Plan { path: Some(_) })));
        assert_eq!(plain.yolo, None, "{NOT_ITS_OWN}");
        assert_eq!((plain.workflow, plain.thinking), (Some(false), None));
        assert_eq!(plain.mode, Some(SessionMode::Build));
    }

    /// Its rules stay behind. A `/new` and a `/reload` of a blank tab must not allow what the
    /// user denied.
    #[test_case(RuleEffect::Deny, None ; "a_deny")]
    #[test_case(RuleEffect::Allow, Some(true) ; "an_allow")]
    fn a_deny_takes_the_yolo_with_it(effect: RuleEffect, left: Option<bool>) {
        let mut app = test_app();
        app.change(ConfigChange::Yolo { on: true });
        let rule = PermissionRule {
            layer: RuleLayer::Session,
            tool: TOOL.to_owned(),
            scope: None,
            effect,
        };
        hear_rules(&mut app, vec![rule]);

        assert_eq!(app.tab_left().config.yolo, left);
        assert_eq!(new_sessions_yolo(&mut app), left);
    }

    /// One of them may be a deny. A yolo that is off allows nothing, so it goes along.
    #[test_case(true, None ; "one_that_is_on")]
    #[test_case(false, Some(false) ; "one_that_is_off")]
    fn a_yolo_waits_for_the_rules(on: bool, before: Option<bool>) {
        let mut app = test_app();
        for on in [true, on] {
            app.change(ConfigChange::Yolo { on });
        }

        assert_eq!(app.tab_left().config.yolo, before);
        assert_eq!(new_sessions_yolo(&mut app), before);
        hear_rules(&mut app, Vec::new());
        assert_eq!(app.tab_left().config.yolo, Some(on));
        assert_eq!(new_sessions_yolo(&mut app), Some(on));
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
        assert_eq!(app.state.config.fast, !cancel);
        assert_eq!(app.own_config().fast, Some(!cancel));

        let mut model = app.state.model.clone();
        model.supports_fast_override = Some(FastSupport::Supported);
        app.state.update_model(&model);
        assert_eq!(app.state.fast, !cancel);
        assert!(!app.state.pending_fast());
        assert_eq!(app.state.config.fast, !cancel);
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
