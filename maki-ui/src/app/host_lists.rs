//! What the plugins of this machine show in windows of their own, for a tab on another
//! host: the sessions of its folder, its files behind an `@`, and the todo list. And what
//! only that host knows of its providers: their names, and what is left of the quota.

use std::collections::HashMap;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_agent::FileIndex;
use maki_protocol::{
    FileSearch, FoundFiles, ModelInfo, OpenSession, ProviderQuota as ToldQuota, QuotaState,
    SessionId, SessionSummary, StartConfig,
};
use maki_providers::{ModelUsageRow, ProviderUsage, UsageLimit};
use ratatui::text::Line;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use super::elsewhere::policy;
use super::{App, InputWriter, MAIN_CHAT};
use crate::components::input::InputAction;
use crate::components::question_form::one_line;
use crate::components::session_picker::SessionPickerAction;
use crate::components::todo_panel::TodoPanel;
use crate::components::usage_modal::{ProviderQuota, UsageFetchState};
use crate::components::{Action, Reply};
use crate::repaint::Dirty;

const MENTION: char = '@';
/// It ends a mention, as in the popup of a local tab.
const MENTION_END: char = ' ';
const NO_ANSWER: &str = "the host gave no answer";

/// A question to the host. Dropping it takes the question back.
struct Asked<T>(Option<oneshot::Receiver<Result<T, String>>>);

impl<T> Default for Asked<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Asked<T> {
    /// In place of the last one, whose answer nobody waits for any more.
    fn ask(&mut self) -> Reply<T> {
        let (reply, answer) = oneshot::channel();
        self.0 = Some(answer);
        reply
    }

    /// The answer, once.
    fn answer(&mut self) -> Option<Result<T, String>> {
        let answer = match self.0.as_mut()?.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Closed) => Err(NO_ANSWER.into()),
        };
        self.0 = None;
        Some(answer)
    }
}

pub(super) struct HostLists {
    sessions: Asked<Vec<SessionSummary>>,
    /// What the host found last, for the open file picker. That narrows it at once as the
    /// user types, and the answer of the host takes its place.
    files: FileIndex,
    found: Asked<FoundFiles>,
    /// What `found` or the last answer is for.
    searched: Option<String>,
    /// An `@` opened the file picker, and is still in the box.
    is_mention: bool,
    pub(super) todos: TodoPanel,
    /// What `/usage` has of the fold.
    quota: Vec<ToldQuota>,
}

impl Default for HostLists {
    fn default() -> Self {
        Self {
            sessions: Asked::default(),
            files: FileIndex::detached(""),
            found: Asked::default(),
            searched: None,
            is_mention: false,
            todos: TodoPanel::default(),
            quota: Vec::new(),
        }
    }
}

/// What the host calls its providers, by slug, without those it has no name for.
pub(super) fn provider_names(models: &[ModelInfo]) -> HashMap<String, String> {
    let named = models.iter().filter_map(|model| {
        let (slug, _) = model.spec.split_once('/')?;
        let name = model.provider_name.as_deref()?;
        Some((slug.to_owned(), one_line(name)))
    });
    named.collect()
}

/// As `/usage` has it of a provider of this machine.
fn quota_of(told: &ToldQuota) -> ProviderQuota {
    let state = match &told.state {
        QuotaState::Loading => UsageFetchState::Loading,
        QuotaState::Unsupported => UsageFetchState::Unsupported,
        QuotaState::Failed { message } => UsageFetchState::Error(one_line(message)),
        QuotaState::Ready {
            plan,
            limits,
            models_today,
        } => {
            let limits = limits.iter().map(|limit| UsageLimit {
                label: one_line(&limit.label),
                percentage: limit.percentage,
                reset_at: limit.reset_at,
                detail: limit.detail.as_deref().map(one_line),
            });
            let by_model_today = models_today.iter().map(|spend| ModelUsageRow {
                model: one_line(&spend.model),
                input_tokens: spend.input_tokens,
                output_tokens: spend.output_tokens,
                total_tokens: spend.total_tokens,
                spend_microdollars: spend.spend_microdollars,
            });
            UsageFetchState::Ready(ProviderUsage {
                plan: plan.as_deref().map(one_line),
                limits: limits.collect(),
                by_model_today: by_model_today.collect(),
            })
        }
    };
    let name = told.provider_name.as_ref().unwrap_or(&told.provider);
    ProviderQuota {
        slug: told.provider.as_str().into(),
        name: Some(one_line(name)),
        state,
    }
}

impl App {
    pub(super) fn open_sessions(&mut self) -> Vec<Action> {
        if let Some(why) = self.cannot_open() {
            self.flash(why.into());
            return vec![];
        }
        let cwd = self.state.session.cwd.clone().into();
        let Some(elsewhere) = &mut self.elsewhere else {
            return vec![];
        };
        self.session_picker.open();
        let reply = elsewhere.lists.sessions.ask();
        vec![Action::ListSessions { cwd, reply }]
    }

    pub(super) fn pick_session(&mut self, action: SessionPickerAction) -> Vec<Action> {
        let current = SessionId(self.state.session.id.to_string());
        let id = match action {
            SessionPickerAction::Open(id) if id != current => id,
            SessionPickerAction::New => return self.new_elsewhere(),
            SessionPickerAction::Open(_) | SessionPickerAction::Consumed => return vec![],
        };
        if let Some(why) = self.cannot_open() {
            self.flash(why.into());
            return vec![];
        }
        self.set_active_chat(MAIN_CHAT);
        let request = OpenSession::Resume {
            id,
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        vec![Action::OpenElsewhere {
            request: Box::new(request),
            draft: None,
        }]
    }

    /// Over the files of the host. `false` while it is out of reach.
    pub(super) fn open_hosts_files(&mut self) -> bool {
        if let Some(why) = self.out_of_reach() {
            self.flash(why.into());
            return false;
        }
        if let Some(elsewhere) = &mut self.elsewhere {
            let lists = &mut elsewhere.lists;
            lists.files = FileIndex::detached("");
            lists.searched = None;
            lists.is_mention = false;
            self.file_picker.open_elsewhere(&lists.files);
        }
        true
    }

    /// Whether `key` is an `@` that starts a word, which goes into the box and opens the
    /// file picker over it.
    pub(super) fn starts_mention(&mut self, key: KeyEvent) -> bool {
        let is_typed = key.code == KeyCode::Char(MENTION)
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if !is_typed || !self.input_focused() || self.out_of_reach().is_some() {
            return false;
        }
        let buffer = &self.input_box.buffer;
        let before = &buffer.value()[..buffer.cursor_byte()];
        if !before.is_empty() && !before.ends_with(char::is_whitespace) {
            return false;
        }
        self.type_in(&MENTION.to_string());
        self.open_hosts_files();
        if let Some(elsewhere) = &mut self.elsewhere {
            elsewhere.lists.is_mention = true;
        }
        true
    }

    fn is_mention(&self) -> bool {
        let lists = self.elsewhere.as_ref().map(|it| &it.lists);
        lists.is_some_and(|lists| lists.is_mention)
    }

    fn type_in(&mut self, text: &str) {
        if let InputAction::Changed = self.input_box.handle_paste(text) {
            self.input_changed(InputWriter::Anyone);
        }
    }

    pub(super) fn ends_mention(&mut self, key: KeyEvent) -> bool {
        let ends = key.code == KeyCode::Char(MENTION_END) && self.is_mention();
        if ends {
            self.leave_files();
            self.type_in(&MENTION_END.to_string());
        }
        ends
    }

    /// Closes the file picker without a pick. What was typed in it goes behind the `@`, as
    /// it may have been no file at all.
    pub(super) fn leave_files(&mut self) {
        let typed = self.file_picker.query().map(str::to_owned);
        self.file_picker.close();
        if let Some(typed) = typed.filter(|_| self.is_mention()) {
            self.type_in(&typed);
        }
    }

    /// What a pick of `path` puts in the box. For a mention it takes the place of the `@`.
    pub(super) fn picked(&mut self, path: String) -> String {
        if !self.is_mention() {
            return path;
        }
        let buffer = &mut self.input_box.buffer;
        if buffer.value()[..buffer.cursor_byte()].ends_with(MENTION) {
            buffer.remove_char();
        }
        format!("{path}{MENTION_END}")
    }

    /// Another host asks its providers itself, since the plan is on its login. The tab shows
    /// each answer as it comes and waits for none.
    pub(super) fn refresh_usage(&mut self) -> Vec<Action> {
        if self.elsewhere.is_none() {
            return vec![Action::RefreshUsage];
        }
        let over = self.is_over().then(|| self.why_over());
        match over.or_else(|| self.out_of_reach()) {
            Some(why) => self.flash(why.into()),
            None => self.queue.read_quota(),
        }
        vec![]
    }

    /// Takes in what the host answered and asks what the pickers need next. Ahead of the
    /// ticks of the file picker and the windows, which draw it.
    pub(super) fn tick_host_lists(&mut self) -> Dirty {
        if self.elsewhere.is_none() {
            return Dirty::NO;
        }
        self.tick_quota();
        self.tick_sessions() | self.tick_hosts_files() | self.tick_todos() | self.tick_task_list()
    }

    /// An open `/usage` finds it in the slot on the same tick, and owes the frame.
    fn tick_quota(&mut self) {
        let Some(elsewhere) = &mut self.elsewhere else {
            return;
        };
        let known = &mut elsewhere.lists.quota;
        if *known != self.view.quota {
            known.clone_from(&self.view.quota);
            let quotas = known.iter().map(quota_of).collect();
            self.usage_slot.store(Some(Arc::new(quotas)));
        }
    }

    /// `false` without a list to show or hide.
    pub(super) fn toggle_todos(&mut self) -> bool {
        let elsewhere = self.elsewhere.as_mut();
        elsewhere.is_some_and(|it| it.lists.todos.toggle())
    }

    pub(super) fn todos_hint(&self) -> Option<Line<'static>> {
        self.elsewhere.as_ref()?.lists.todos.hint()
    }

    fn tick_todos(&mut self) -> Dirty {
        let task = self.active_task_id();
        let Some(elsewhere) = &mut self.elsewhere else {
            return Dirty::NO;
        };
        elsewhere.lists.todos.sync(&task, &mut self.float_mgr)
    }

    fn tick_sessions(&mut self) -> Dirty {
        let Some(elsewhere) = &mut self.elsewhere else {
            return Dirty::NO;
        };
        let asked = &mut elsewhere.lists.sessions;
        if !self.session_picker.is_open() {
            *asked = Asked::default();
            return Dirty::NO;
        }
        match asked.answer() {
            None => return Dirty::NO,
            Some(Ok(told)) => {
                let current = SessionId(self.state.session.id.to_string());
                self.session_picker.show(told, &current);
            }
            Some(Err(why)) => {
                self.session_picker.close();
                self.flash(why);
            }
        }
        Dirty::YES
    }

    /// The picker draws what `files` has, so nothing here owes a frame but a refusal.
    fn tick_hosts_files(&mut self) -> Dirty {
        let Some(elsewhere) = &mut self.elsewhere else {
            return Dirty::NO;
        };
        let lists = &mut elsewhere.lists;
        let Some(query) = self.file_picker.query() else {
            lists.found = Asked::default();
            return Dirty::NO;
        };
        match lists.found.answer() {
            None => {}
            Some(Ok(FoundFiles { paths, complete })) => {
                if !complete {
                    lists.searched = None;
                }
                lists.files.publish(paths, complete);
            }
            Some(Err(why)) => {
                self.leave_files();
                self.flash(why);
                return Dirty::YES;
            }
        }
        if lists.searched.as_deref() != Some(query) {
            lists.searched = Some(query.to_owned());
            let search = FileSearch {
                cwd: self.state.session.cwd.clone().into(),
                query: query.to_owned(),
            };
            let reply = lists.found.ask();
            let ask = Action::ListFiles { search, reply };
            self.pending_actions.push(ask);
        }
        Dirty::NO
    }
}
