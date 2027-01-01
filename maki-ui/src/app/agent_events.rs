//! What the host asks the user, as its fold has it.

use maki_config::ToolKey;
use maki_protocol::{
    Ask, AskId, AskResolver, PendingAsk, PermissionAsk, SessionId, SubscriptionId,
};

use super::{App, MAIN_CHAT};
use crate::agent::shared_queue::name_of;
use crate::components::permission_prompt::Asker;
use crate::components::{DisplayMessage, DisplayRole};

const ANSWERED_ON: &str = "answered on";

impl App {
    /// The subagent the call `call` opened, the running one of several.
    pub(super) fn child_of(&self, call: &str) -> Option<SessionId> {
        let subagents = self.view.subagents.values();
        subagents
            .filter(|subagent| subagent.origin.parent_tool_call.0 == *call)
            .max_by_key(|subagent| subagent.ended.is_none())
            .map(|subagent| subagent.origin.child.clone())
    }

    /// Has the queue panel of chat `idx` show what waits for the subagent `child`.
    pub(super) fn show_inbox(&mut self, idx: usize, child: &SessionId) {
        if let Some(thread) = self.view.children.get(child) {
            self.chats[idx].show_inbox(&thread.inbox);
        }
    }

    /// The chat of the subagent `call` opened was ended, and taken back since.
    pub(super) fn resume_chat(&mut self, idx: usize, call: &str) {
        if let Some(child) = self.child_of(call) {
            self.show_inbox(idx, &child);
        }
        self.show_logins(|_, chat| chat == idx);
    }

    fn knows_ask(&self, ask: &AskId) -> bool {
        self.answered_asks.contains(ask)
            || self.permission_prompt.holds(ask)
            || self.host_forms.holds(ask)
    }

    /// Puts up what the fold says stands. An ask that is over goes off the screen, and the
    /// guidance the user was typing for it stays as a draft in the input. One that `is_new` gets
    /// its prompt, unless it has one or its answer is on its way: the host can announce an ask
    /// again.
    pub(super) fn follow_asks(&mut self, is_new: impl Fn(&AskId) -> bool) {
        let asks = self.view.asks.clone();
        let stands = |ask: &AskId| asks.iter().any(|pending| pending.id == *ask);
        self.answered_asks.retain(&stands);
        let held = self.permission_prompt.asks().chain(self.host_forms.asks());
        let over: Vec<AskId> = held.filter(|ask| !stands(ask)).cloned().collect();
        for ask in &over {
            let withdrawn = self.permission_prompt.withdraw(ask);
            let withdrawn = withdrawn.or_else(|| self.host_forms.withdraw(ask));
            if let Some(draft) = withdrawn.and_then(|withdrawn| withdrawn.draft) {
                self.keep_draft(&draft);
            }
        }
        for PendingAsk { id, ask, origin } in asks {
            if !is_new(&id) || self.knows_ask(&id) {
                continue;
            }
            match ask {
                Ask::Permission(permission) => {
                    let subagent = origin.map(|origin| origin.parent_tool_call.0);
                    self.ask_permission(id, subagent, *permission);
                }
                asked @ Ask::Question { .. } => {
                    self.open_prompt(|app| app.host_forms.push(id, asked));
                }
                // A row of its chat says it, see [`Self::show_logins`].
                Ask::Auth { .. } => {}
            }
        }
    }

    /// The host that asked is gone or the tab is, so nobody hears an answer any more.
    pub(super) fn withdraw_asks(&mut self) {
        self.view.asks.clear();
        self.follow_asks(|_| false);
    }

    /// About a call of the session, or of the subagent the call `subagent` opened. The answer
    /// goes back as a command, so every client sees it settled.
    fn ask_permission(&mut self, ask: AskId, subagent: Option<String>, permission: PermissionAsk) {
        let PermissionAsk {
            tool_call,
            tool,
            scopes,
            reason,
            project_answers,
            ..
        } = permission;
        let tool = ToolKey::parse(&tool).unwrap_or_else(|_| ToolKey::Native(tool.into()));
        let asker = Asker {
            id: tool_call.0,
            subagent_id: subagent,
            ask,
        };
        self.open_prompt(|app| {
            app.permission_prompt
                .push(asker, tool, scopes, project_answers, reason);
        });
    }

    /// The fold has `ask` no more. When another client answered it while it was on screen, or
    /// ahead of the tab's own answer, the user hears where.
    pub(super) fn ask_resolved(
        &mut self,
        ask: &AskId,
        resolver: &AskResolver,
        by: Option<&SubscriptionId>,
    ) {
        let is_own = self.queue.tab.is_own(by);
        if let Some(by) = by.filter(|by| !is_own && !by.is_plugins())
            && matches!(resolver, AskResolver::Answered)
            && self.knows_ask(ask)
        {
            self.flash(format!("{ANSWERED_ON} {}", name_of(by, &self.view)));
        }
        self.follow_asks(|_| false);
    }

    /// Joins `draft` to what the input holds, below it, so neither is lost.
    pub(super) fn keep_draft(&mut self, draft: &str) {
        let buffer = &mut self.input_box.buffer;
        buffer.move_to_end();
        if !buffer.value().trim().is_empty() {
            buffer.add_line();
        }
        buffer.insert_text(draft);
    }

    /// The chat whose run waits on `pending`, an expired login. `None` for one the
    /// user answered, and for a run the tab left: the host withdraws that ask as the
    /// run ends.
    fn chat_of_login(&self, pending: &PendingAsk) -> Option<usize> {
        if !matches!(pending.ask, Ask::Auth { .. }) || self.answered_asks.contains(&pending.id) {
            return None;
        }
        let Some(origin) = &pending.origin else {
            return (!self.root_cut).then_some(MAIN_CHAT);
        };
        let idx = self.chat_of_subagent(origin)?;
        (self.follows_chat(idx) && !self.chats[idx].is_finished()).then_some(idx)
    }

    /// The logins that wait for the user's Enter, each with the chat of its run.
    pub(super) fn lapsed_logins(&self) -> impl Iterator<Item = (&AskId, usize)> {
        let asks = self.view.asks.iter();
        asks.filter_map(|pending| Some((&pending.id, self.chat_of_login(pending)?)))
    }

    /// Tells the user what the lapsed logins `picks` names wait for. One of a
    /// subagent shows in the main chat too, where the user is.
    pub(super) fn show_logins(&mut self, picks: impl Fn(&AskId, usize) -> bool) {
        let lapsed = self.lapsed_logins().filter(|&(ask, idx)| picks(ask, idx));
        let chats: Vec<usize> = lapsed.map(|(_, idx)| idx).collect();
        for idx in chats {
            let row = DisplayMessage::new(DisplayRole::Error, self.login_expired());
            if idx != MAIN_CHAT {
                self.main_chat().push(row.clone());
            }
            self.chats[idx].push(row);
            if self.chats[idx].plugin.is_none() {
                self.open_prompt(|_| {});
            }
        }
    }
}
