//! What the session asks its clients: a permission, a question or a login. The router knows who
//! waits for the answer, and the fold what is asked.

use maki_agent::SubagentInfo;
use maki_protocol::{Ask, AskId, AskResolver, Origin, PermissionAsk, SessionEvent, ToolCallId};

use super::Driver;
use crate::asks::{RaisedQuestion, Waiter};
use crate::host::log::EventLog;
use crate::host::mint;

impl Driver {
    /// Tells the clients of an ask, and plugins too if none of them shows it.
    fn raise(
        &mut self,
        origin: Option<Origin>,
        call: Option<ToolCallId>,
        waiter: Waiter,
        ask: Ask,
    ) {
        let attended = attended(&self.log, &waiter);
        let id = AskId(mint());
        let (at, by) = (id.clone(), origin.clone());
        if !self.router.park(at, by, call, waiter, attended) {
            return;
        }
        let raised = SessionEvent::Ask {
            id: id.clone(),
            ask,
        };
        self.log.publish(origin, None, raised);
        if !attended {
            self.announce_pending(&id);
        }
    }

    /// `ask` as the agent sent it, which has the input of its call from here.
    pub(super) fn ask_permission(
        &mut self,
        mut ask: Box<PermissionAsk>,
        subagent: Option<&SubagentInfo>,
    ) {
        let origin = self.asker(subagent);
        let call = ask.tool_call.clone();
        let Some(waiter) = self.router.permission_waiter(&call.0, subagent) else {
            return;
        };
        let thread = self.log.view.thread(origin.as_ref());
        let state = thread.and_then(|thread| thread.calls.get(&call));
        let input = state.and_then(|state| state.call.raw_input.as_deref().cloned());
        ask.raw_input = input.unwrap_or_default();
        self.raise(origin, Some(call), waiter, Ask::Permission(ask));
    }

    /// The run of `subagent`, or the one of the session, waits for its user to sign
    /// in again. With no client attached that shows a login it fails instead.
    pub(super) fn ask_login(&mut self, subagent: Option<&SubagentInfo>) {
        let origin = self.asker(subagent);
        if let Some(waiter) = self.router.login_waiter(subagent) {
            let provider = self.provider_of(origin.as_ref());
            self.raise(origin, None, waiter, Ask::Auth { provider });
        }
    }

    /// The provider that `origin` runs on, or the session. Every model is named
    /// `provider/model`.
    fn provider_of(&self, origin: Option<&Origin>) -> String {
        let view = &self.log.view;
        let of_subagent =
            origin.and_then(|origin| view.subagents.get(&origin.child)?.model.as_ref());
        let of_session = view.config.as_ref().map(|config| &config.model);
        let model = of_subagent.or(of_session).map_or("", String::as_str);
        let (provider, _) = model.split_once('/').unwrap_or((model, ""));
        provider.to_owned()
    }

    /// The subagent that asks, `None` for the session itself.
    fn asker(&self, subagent: Option<&SubagentInfo>) -> Option<Origin> {
        let call = &subagent?.parent_tool_use_id;
        self.projection.origin(call).cloned()
    }

    pub(super) fn on_question(&mut self, raised: RaisedQuestion) {
        let RaisedQuestion {
            questions,
            call,
            scope,
            reply,
        } = raised;
        // Its call was cancelled before the question got here.
        if reply.is_closed() {
            return;
        }
        let ask = Ask::Question {
            questions,
            tool_call: call.clone(),
        };
        self.raise(None, call, Waiter::Question { reply, scope }, ask);
    }

    /// Follows a change of `Clients`. An ask nobody attends any more starts
    /// its wait, and plugins hear of it.
    pub(super) fn reattend(&mut self) {
        let log = &self.log;
        let deserted = self.router.reattend(|waiter| attended(log, waiter));
        for id in deserted {
            self.announce_pending(&id);
        }
    }

    /// Fires `AskPending` for an ask nobody attends.
    fn announce_pending(&self, id: &AskId) {
        let Some(lua) = &self.lua else {
            return;
        };
        if let Some(pending) = self.log.view.asks.iter().find(|pending| pending.id == *id) {
            lua.ask_pending(
                &self.session,
                id,
                &pending.ask,
                self.log.view.title.as_deref(),
            );
        }
    }

    pub(super) fn publish_resolved(
        &mut self,
        asks: Vec<(AskId, Option<Origin>)>,
        resolver: AskResolver,
    ) {
        for (id, origin) in asks {
            let resolver = resolver.clone();
            let resolved = SessionEvent::AskResolved { id, resolver };
            self.log.publish(origin, None, resolved);
        }
    }
}

/// Whether a client that shows the ask is attached (decision 5).
fn attended(log: &EventLog, waiter: &Waiter) -> bool {
    let mut clients = log.clients().iter();
    clients.any(|client| waiter.is_shown_by(&client.subscriber.asks))
}
