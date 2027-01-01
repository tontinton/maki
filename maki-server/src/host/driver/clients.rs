//! Who is attached to the session and who leaves it, and what plugins show to them.

use maki_agent::{InputSource, SessionEndReason};
use maki_lua::UiAction;
use maki_protocol::{
    ApiError, AskKinds, ClientKind, EndReason, ResumePoint, SessionEvent, SessionTotals,
    Subscriber, Subscription, SubscriptionId, UiAnswer, UiAsk, UiCallId, UiEvent,
};
use tokio::sync::oneshot;

use super::Driver;
use crate::host::log::{Client, EventLog};
use crate::host::not_subscribed;

impl Driver {
    /// What a plugin shows in the session, see [`route`].
    ///
    /// [`route`]: crate::host::asked::route
    pub(in crate::host) fn show(&mut self, action: UiAction) {
        if let Some(ui) = &mut self.ui {
            ui.show(action, &mut self.log, &mut self.draft_acks);
        }
    }

    /// What a plugin wants of a client. Without an answer nobody does it.
    pub(in crate::host) fn ask_client(
        &mut self,
        to: Option<SubscriptionId>,
        ask: UiAsk,
        reply: oneshot::Sender<(UiCallId, UiAnswer)>,
    ) {
        if let Some(ui) = &mut self.ui {
            ui.ask(to, ask, reply, &mut self.log, &mut self.draft_acks);
        }
    }

    /// The text a client edited is in its file, or why it is not.
    pub(in crate::host) fn call_over(&mut self, call: UiCallId, failed: Option<String>) {
        let over = SessionEvent::Ui(UiEvent::CallOver { call, failed });
        self.log.publish(None, None, over);
    }

    /// Somebody opens the live session and has yet to attach, so it does not end for being
    /// left. Answered with `false` by one that is on its way out.
    pub(in crate::host) fn stay(&mut self, reply: oneshot::Sender<bool>) {
        let stays = !self.is_leaving();
        self.is_left &= !stays;
        let _ = reply.send(stays);
    }

    pub(in crate::host) fn close(
        &mut self,
        plugins: SessionEndReason,
        reason: EndReason,
        reply: oneshot::Sender<SessionTotals>,
    ) {
        self.closers.push(reply);
        self.stop(plugins, reason);
    }

    pub(in crate::host) fn subscribe(
        &mut self,
        subscriber: Subscriber,
        resume: Option<ResumePoint>,
        rebind: Option<SubscriptionId>,
        reply: oneshot::Sender<Subscription>,
    ) {
        let rebinding = rebind.clone();
        // One that answers none, like the daemon as it looks at a session, has no user.
        let has_user = subscriber.asks != AskKinds::default();
        let subscription = self.log.attach(subscriber, resume, rebind);
        self.is_left = false;
        self.registration
            .subscribed(&self.session, &subscription.id);
        self.reattend();
        if has_user {
            for text in self.notices.take().into_iter().flatten() {
                self.log.publish(None, None, SessionEvent::Notice { text });
            }
        }
        if let Err(unclaimed) = reply.send(subscription)
            && rebinding.as_ref() != Some(&unclaimed.id)
        {
            // Nobody got this new subscription, so it must not attend asks for a whole
            // grace. A rebind whose reply was lost keeps its grace, like any lost stream.
            let _ = self.detach(&unclaimed.id);
        }
    }

    /// Final: its asks reroute at once per `unattended_asks`, and its items
    /// still run.
    pub(in crate::host) fn detach(
        &mut self,
        subscription: &SubscriptionId,
    ) -> Result<(), ApiError> {
        if !self.log.detach(subscription) {
            return Err(not_subscribed(subscription));
        }
        self.unsubscribed(subscription);
        self.reattend();
        Ok(())
    }

    pub(super) fn unsubscribed(&mut self, subscription: &SubscriptionId) {
        self.is_left = self.ends_left && self.log.clients().is_empty();
        self.registration.unsubscribed(subscription);
        if let Some(ui) = &mut self.ui {
            ui.left(subscription, &mut self.log, &mut self.draft_acks);
        }
    }
}

/// Where plugins read a prompt came from: the frontend that sent it. An
/// item whose sender left reads as headless, since nobody is there. One of a plugin
/// comes from a TUI if the session has one, as that is where the user sees it.
pub(super) fn source(log: &EventLog, by: Option<&SubscriptionId>) -> InputSource {
    let is_tui = |client: &&Client| client.subscriber.client.kind == ClientKind::Tui;
    let client = by.and_then(|by| match by.is_plugins() {
        true => log.clients().iter().find(is_tui),
        false => log.client(by),
    });
    match client.map(|client| &client.subscriber.client.kind) {
        Some(ClientKind::Tui) => InputSource::Tui,
        Some(ClientKind::Acp) => InputSource::Acp,
        Some(ClientKind::Print | ClientKind::Sdk) | None => InputSource::Headless,
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::ClientInfo;
    use test_case::test_case;

    use super::*;
    use crate::host::HostSettings;

    const SENDER: &str = "s-1";

    /// A handler that goes by it must not take the TUI for `-p`.
    #[test_case(Some(ClientKind::Tui), InputSource::Tui ; "in_front_of_a_tui")]
    #[test_case(Some(ClientKind::Sdk), InputSource::Headless ; "in_front_of_an_sdk")]
    #[test_case(None, InputSource::Headless ; "in_front_of_nobody")]
    fn a_prompt_of_a_plugin_comes_from_the_tui(kind: Option<ClientKind>, expected: InputSource) {
        let mut log = EventLog::new(&HostSettings::default());
        let _streams: Vec<_> = kind
            .into_iter()
            .map(|kind| {
                let client = ClientInfo {
                    name: SENDER.into(),
                    version: SENDER.into(),
                    kind,
                };
                let asks = AskKinds::default();
                log.attach(Subscriber { asks, client }, None, None)
            })
            .collect();
        let by = SubscriptionId::plugins();
        assert_eq!(source(&log, Some(&by)), expected);
    }
}
