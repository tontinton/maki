//! A session's numbered events, the view they fold to, and the subscriber
//! they go to.

use std::future::pending;

use futures::stream;
use maki_protocol::{
    ApiError, Ask, AttachedClient, ContextFill, LogEpoch, Origin, Seq, Sequenced, SessionEvent,
    SessionTotals, SessionView, Subscriber, Subscription, SubscriptionId, ThreadView,
    ToolBodyPatch, feature,
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use super::{mint, unsupported};

pub(super) struct Log {
    epoch: LogEpoch,
    seq: u64,
    pub(super) view: SessionView,
    pub(super) attached: Option<Attached>,
}

pub(super) struct Attached {
    pub(super) id: SubscriptionId,
    pub(super) subscriber: Subscriber,
    feed: UnboundedSender<Sequenced>,
}

impl Attached {
    pub(super) fn live(&self) -> bool {
        !self.feed.is_closed()
    }
}

impl Log {
    pub(super) fn new() -> Self {
        Self {
            epoch: LogEpoch(mint()),
            seq: 0,
            view: SessionView::default(),
            attached: None,
        }
    }

    pub(super) fn publish(
        &mut self,
        origin: Option<Origin>,
        by: Option<SubscriptionId>,
        event: SessionEvent,
    ) {
        self.seq += 1;
        let sequenced = Sequenced {
            seq: Seq(self.seq),
            origin,
            by,
            event,
        };
        self.view.apply(&sequenced);
        if let Some(attached) = &self.attached {
            let _ = attached.feed.send(sequenced);
        }
    }

    pub(super) fn live_subscriber(&self) -> Option<&Attached> {
        self.attached.as_ref().filter(|attached| attached.live())
    }

    /// Resolves once the attached subscriber's stream is dropped.
    pub(super) async fn dropped(&self) {
        match &self.attached {
            Some(attached) => attached.feed.closed().await,
            None => pending().await,
        }
    }

    /// A rebind of the attached subscription takes it over and ends its old
    /// stream. Any other subscribe while one is attached is refused until
    /// WP10.
    pub(super) fn attach(
        &mut self,
        subscriber: Subscriber,
        rebind: Option<SubscriptionId>,
    ) -> Result<Subscription, ApiError> {
        let id = match (&self.attached, rebind) {
            (Some(attached), Some(rebind)) if attached.id == rebind => rebind,
            (Some(_), _) => return Err(unsupported(feature::SEVERAL_SUBSCRIBERS)),
            (None, _) => SubscriptionId(mint()),
        };
        let (feed, mut events) = unbounded_channel();
        let head = Seq(self.seq);
        let replay_complete = Sequenced {
            seq: head,
            origin: None,
            by: None,
            event: SessionEvent::ReplayComplete,
        };
        for sequenced in prefix(&self.view, head)
            .into_iter()
            .chain([replay_complete])
        {
            let _ = feed.send(sequenced);
        }
        let client = AttachedClient {
            subscription: id.clone(),
            subscriber: subscriber.clone(),
        };
        self.attached = Some(Attached {
            id: id.clone(),
            subscriber,
            feed,
        });
        self.publish(
            None,
            Some(id.clone()),
            SessionEvent::Clients {
                clients: vec![client],
            },
        );
        Ok(Subscription {
            id,
            epoch: self.epoch.clone(),
            events: Box::pin(stream::poll_fn(move |cx| events.poll_recv(cx))),
        })
    }

    /// `false` when `subscription` is not the attached one.
    pub(super) fn detach(&mut self, subscription: &SubscriptionId) -> bool {
        if self
            .attached
            .as_ref()
            .is_none_or(|attached| attached.id != *subscription)
        {
            return false;
        }
        self.attached = None;
        self.publish(
            None,
            Some(subscription.clone()),
            SessionEvent::Clients {
                clients: Vec::new(),
            },
        );
        true
    }
}

/// Ordinary events, all at `seq`, that fold to `view` from an empty one
/// (decision 11): the full-replace state, then each thread's history, runs,
/// calls, spend and what is still streaming, then the asks.
fn prefix(view: &SessionView, seq: Seq) -> Vec<Sequenced> {
    let mut prefix = Prefix {
        seq,
        events: Vec::new(),
    };
    if let Some(config) = &view.config {
        prefix.push(
            None,
            SessionEvent::Config {
                config: config.clone(),
            },
        );
    }
    if let Some(title) = &view.title {
        prefix.push(
            None,
            SessionEvent::Title {
                title: title.clone(),
            },
        );
    }
    if !view.draft.is_empty() {
        prefix.push(
            None,
            SessionEvent::Draft {
                text: view.draft.clone(),
            },
        );
    }
    prefix.replace(&view.models, |models| SessionEvent::Models { models });
    prefix.replace(&view.tools, |tools| SessionEvent::Tools { tools });
    prefix.replace(&view.commands, |commands| SessionEvent::Commands {
        commands,
    });
    prefix.replace(&view.mcp, |servers| SessionEvent::Mcp { servers });
    prefix.replace(&view.plan, |entries| SessionEvent::Plan { entries });
    prefix.replace(&view.queue, |items| SessionEvent::Queue { items });
    prefix.replace(&view.background, |tasks| SessionEvent::Background { tasks });
    prefix.replace(&view.clients, |clients| SessionEvent::Clients { clients });
    let model = view
        .config
        .as_ref()
        .map_or("", |config| config.model.as_str());
    prefix.thread(None, &view.root, view.context.as_ref(), model);
    for subagent in view.subagents.values() {
        prefix.push(
            None,
            SessionEvent::Subagent {
                origin: subagent.origin.clone(),
                name: subagent.name.clone(),
                prompt: subagent.prompt.clone(),
                model: subagent.model.clone(),
                parent_call: subagent.parent_call.clone(),
                options: subagent.options.clone(),
                started_at: subagent.started_at,
                context_tokens: subagent.context_tokens,
                ended: subagent.ended.clone(),
            },
        );
    }
    for (child, thread) in &view.children {
        if let Some(subagent) = view.subagents.get(child) {
            prefix.thread(Some(&subagent.origin), thread, None, model);
        }
    }
    for pending in &view.asks {
        let origin = match &pending.ask {
            Ask::Permission(permission) => permission.origin.as_ref(),
            _ => None,
        };
        prefix.push(
            origin,
            SessionEvent::Ask {
                id: pending.id.clone(),
                ask: pending.ask.clone(),
            },
        );
    }
    prefix.events
}

struct Prefix {
    seq: Seq,
    events: Vec<Sequenced>,
}

impl Prefix {
    fn push(&mut self, origin: Option<&Origin>, event: SessionEvent) {
        self.push_by(origin, None, event);
    }

    fn push_by(
        &mut self,
        origin: Option<&Origin>,
        by: Option<&SubscriptionId>,
        event: SessionEvent,
    ) {
        self.events.push(Sequenced {
            seq: self.seq,
            origin: origin.cloned(),
            by: by.cloned(),
            event,
        });
    }

    fn replace<T: Clone>(&mut self, list: &[T], event: impl FnOnce(Vec<T>) -> SessionEvent) {
        if !list.is_empty() {
            self.push(None, event(list.to_vec()));
        }
    }

    /// Runs come before calls, since a run's end fails the calls still open.
    /// The spend rides a `Usage` that spent nothing itself, under the
    /// message the last one named.
    fn thread(
        &mut self,
        origin: Option<&Origin>,
        thread: &ThreadView,
        context: Option<&ContextFill>,
        model: &str,
    ) {
        self.push(
            origin,
            SessionEvent::HistoryReset {
                keep_through: None,
                messages: thread.transcript.clone(),
            },
        );
        for record in &thread.runs {
            self.push_by(
                origin,
                record.by.as_ref(),
                SessionEvent::RunStarted {
                    run: record.run.clone(),
                    cause: record.cause.clone(),
                },
            );
            if let Some(end) = &record.ended {
                self.push(
                    origin,
                    SessionEvent::RunEnded {
                        run: record.run.clone(),
                        outcome: end.outcome.clone(),
                        totals: end.totals.clone(),
                    },
                );
            }
        }
        for state in thread.calls.values() {
            self.push(
                origin,
                SessionEvent::ToolCall {
                    call: state.call.clone(),
                },
            );
            if let Some(body) = &state.body {
                self.push(
                    origin,
                    SessionEvent::ToolBody {
                        call: state.call.id.clone(),
                        body: ToolBodyPatch::Plain { text: body.clone() },
                    },
                );
            }
            if state.movable {
                self.push(
                    origin,
                    SessionEvent::ToolMovable {
                        call: state.call.id.clone(),
                        movable: true,
                    },
                );
            }
        }
        if let Some(message) = &thread.last_usage {
            self.push(
                origin,
                SessionEvent::Usage {
                    message: message.clone(),
                    model: model.to_owned(),
                    turn: SessionTotals::default(),
                    totals: thread.totals.clone(),
                    context_size: context.and_then(|context| context.size),
                    context_window: context.map_or(0, |context| context.window),
                },
            );
        }
        for streaming in &thread.streaming {
            for chunk in &streaming.chunks {
                self.push(
                    origin,
                    SessionEvent::MessageChunk {
                        message: streaming.id.clone(),
                        kind: chunk.kind.clone(),
                        delta: chunk.text.clone(),
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::testing::fixtures::{Fixture, load};
    use test_case::test_case;

    use super::*;

    fn fold(events: impl IntoIterator<Item = Sequenced>) -> SessionView {
        let mut view = SessionView::default();
        for event in events {
            view.apply(&event);
        }
        view
    }

    #[test_case(Fixture::BackgroundWake ; "background_wake")]
    #[test_case(Fixture::Subagent ; "subagent")]
    #[test_case(Fixture::RetryMidStream ; "retry_mid_stream")]
    #[test_case(Fixture::Cancel ; "cancel")]
    fn the_prefix_folds_to_the_view_it_was_built_from(fixture: Fixture) {
        let view = fold(load(fixture));
        assert_eq!(fold(prefix(&view, Seq(0))), view);
    }
}
