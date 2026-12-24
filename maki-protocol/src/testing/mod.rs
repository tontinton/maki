pub mod fixtures;

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use futures::{StreamExt, stream};

use crate::{
    ApiError, Command, CommandAck, CommandKey, EndReason, HostInfo, ListFilter, LogEpoch,
    LoginFlow, LoginRequest, LoginSite, OpenSession, QueueItemId, RejectCode, ResumePoint, Seq,
    Sequenced, SessionApi, SessionEvent, SessionId, SessionInfo, SessionSummary, SessionTotals,
    SubscribeRequest, Subscription, SubscriptionId, feature,
};

const SUBSCRIPTION_PREFIX: &str = "fake-";
const EPOCH: &str = "fake-epoch";
const KEY_REUSED: &str = "the key was sent before with another command";

/// A host with one session whose log is `events`. A subscription resuming
/// in its epoch replays what follows its `seq`, any other gets the whole log
/// as its prefix, stamped with the head `seq`. Both end the catch-up with `ReplayComplete` and then stay
/// open for what the test `push`es, until `SessionEnded` or a detach. A
/// subscription stays rebindable until detached, as if the grace period never
/// ran out. Every command is recorded with its sender, once per key, and
/// acked whatever its feature: `info` names what a frontend may send. It
/// signs in to nothing.
pub struct FakeHost {
    info: SessionInfo,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    log: Vec<Sequenced>,
    live: HashMap<SubscriptionId, UnboundedSender<Sequenced>>,
    minted: usize,
    rebindable: HashSet<SubscriptionId>,
    acks: HashMap<CommandKey, (Command, CommandAck)>,
    commands: Vec<(SubscriptionId, Command)>,
}

impl State {
    fn ended(&self) -> bool {
        self.log
            .last()
            .is_some_and(|last| matches!(last.event, SessionEvent::SessionEnded { .. }))
    }

    fn head(&self) -> Seq {
        Seq(self.log.last().map_or(0, |last| last.seq.0))
    }

    fn publish(&mut self, event: Sequenced) {
        self.live
            .retain(|_, subscriber| subscriber.unbounded_send(event.clone()).is_ok());
        self.log.push(event);
        if self.ended() {
            self.live.clear();
        }
    }

    fn mint(&mut self) -> SubscriptionId {
        self.minted += 1;
        let id = SubscriptionId(format!("{SUBSCRIPTION_PREFIX}{}", self.minted));
        self.rebindable.insert(id.clone());
        id
    }

    fn catch_up(&self, resume: Option<ResumePoint>) -> Vec<Sequenced> {
        let head = self.head();
        let after = resume
            .filter(|point| point.epoch.0 == EPOCH && point.seq <= head)
            .map(|point| point.seq);
        let mut events: Vec<Sequenced> = match after {
            Some(seen) => self
                .log
                .iter()
                .filter(|event| event.seq > seen)
                .cloned()
                .collect(),
            None => self
                .log
                .iter()
                .map(|event| Sequenced {
                    seq: head,
                    ..event.clone()
                })
                .collect(),
        };
        if !self.ended() {
            events.push(Sequenced {
                seq: head,
                origin: None,
                by: None,
                event: SessionEvent::ReplayComplete,
            });
        }
        events
    }
}

impl FakeHost {
    pub fn new(info: SessionInfo, events: Vec<Sequenced>) -> Self {
        Self {
            info,
            state: Mutex::new(State {
                log: events,
                ..State::default()
            }),
        }
    }

    /// Logs a live event and sends it to every subscriber. `SessionEnded`
    /// ends every stream.
    pub fn push(&self, event: Sequenced) {
        self.state().publish(event);
    }

    pub fn commands(&self) -> Vec<(SubscriptionId, Command)> {
        self.state().commands.clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn known(&self, id: &SessionId) -> Result<(), ApiError> {
        if *id == self.info.id {
            Ok(())
        } else {
            Err(ApiError::NotFound {
                session: id.clone(),
            })
        }
    }

    fn end(&self, id: &SessionId, reason: EndReason) -> Result<SessionTotals, ApiError> {
        self.known(id)?;
        let mut state = self.state();
        if state.ended() {
            return Err(ApiError::Ended {
                session: id.clone(),
            });
        }
        let seq = Seq(state.head().0 + 1);
        state.publish(Sequenced {
            seq,
            origin: None,
            by: None,
            event: SessionEvent::SessionEnded {
                reason,
                failure: None,
                totals: SessionTotals::default(),
            },
        });
        Ok(SessionTotals::default())
    }
}

#[async_trait]
impl SessionApi for FakeHost {
    /// A fork of the session opens the same session: the fake has only one.
    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        match req {
            OpenSession::New { .. } => {}
            OpenSession::Resume { id, .. } | OpenSession::Fork { source: id, .. } => {
                self.known(&id)?
            }
            OpenSession::Unknown(raw) => {
                return Err(ApiError::Unsupported {
                    feature: feature::unknown(None, &raw),
                });
            }
        }
        Ok(self.info.clone())
    }

    async fn list(&self, _filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
        Ok(Vec::new())
    }

    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        let mut state = self.state();
        if state.ended() {
            return Err(ApiError::Ended {
                session: self.info.id.clone(),
            });
        }
        if !state.live.contains_key(sub) {
            return Err(ApiError::NotSubscribed {
                subscription: sub.clone(),
            });
        }
        if let Some((sent, ack)) = state.acks.get(&key) {
            return if *sent == cmd {
                Ok(ack.clone())
            } else {
                Err(ApiError::Rejected {
                    code: RejectCode::KeyReused,
                    message: KEY_REUSED.into(),
                })
            };
        }
        let ack = match &cmd {
            Command::Prompt { .. } | Command::Steer { .. } | Command::Compact { .. } => {
                CommandAck::Queued {
                    item: QueueItemId(key.0.clone()),
                }
            }
            Command::Unknown(raw) => {
                return Err(ApiError::Unsupported {
                    feature: feature::unknown(None, raw),
                });
            }
            _ => CommandAck::Accepted,
        };
        state.acks.insert(key, (cmd.clone(), ack.clone()));
        state.commands.push((sub.clone(), cmd));
        Ok(ack)
    }

    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        self.known(&req.session)?;
        let mut state = self.state();
        let id = match req.rebind {
            Some(old) if state.rebindable.contains(&old) => old,
            _ => state.mint(),
        };
        let catch_up = state.catch_up(req.resume);
        let (sender, live) = unbounded();
        if !state.ended() {
            state.live.insert(id.clone(), sender);
        }
        Ok(Subscription {
            id,
            epoch: LogEpoch(EPOCH.into()),
            events: Box::pin(stream::iter(catch_up).chain(live)),
        })
    }

    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
        let mut state = self.state();
        state.live.remove(sub);
        if state.rebindable.remove(sub) {
            Ok(())
        } else {
            Err(ApiError::NotSubscribed {
                subscription: sub.clone(),
            })
        }
    }

    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
        self.end(&id, EndReason::Closed)
    }

    async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
        self.end(&id, EndReason::Deleted).map(drop)
    }

    fn info(&self) -> HostInfo {
        self.info.host.clone()
    }

    async fn login(&self, _req: LoginRequest, _site: LoginSite) -> Result<LoginFlow, ApiError> {
        Err(no_login())
    }

    async fn logout(&self, _provider: &str) -> Result<(), ApiError> {
        Err(no_login())
    }
}

fn no_login() -> ApiError {
    ApiError::Unsupported {
        feature: feature::LOGIN.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use futures::executor::block_on;
    use test_case::test_case;

    use super::*;
    use crate::{
        AskKinds, Attendance, ClientInfo, ClientKind, HostInfo, PromptInput, RunCause, RunId,
        Subscriber, UiSupport,
    };

    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const CWD: &str = "/work";
    const PROMPT: &str = "hello";
    const KEY: &str = "k-1";
    const RUN: &str = "r-1";
    const CLIENT: &str = "test";
    const OTHER_EPOCH: &str = "before-restart";
    const STRANGER: &str = "never-minted";

    fn info() -> SessionInfo {
        SessionInfo {
            id: SessionId(SESSION.into()),
            cwd: PathBuf::from(CWD),
            history_cwd: None,
            host: HostInfo::default(),
        }
    }

    fn sequenced(seq: u64, event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(seq),
            origin: None,
            by: None,
            event,
        }
    }

    fn log() -> Vec<Sequenced> {
        [
            SessionEvent::Title {
                title: PROMPT.into(),
            },
            SessionEvent::Draft {
                text: PROMPT.into(),
                writers: None,
            },
        ]
        .into_iter()
        .zip(1..)
        .map(|(event, seq)| sequenced(seq, event))
        .collect()
    }

    fn request(resume: Option<ResumePoint>, rebind: Option<SubscriptionId>) -> SubscribeRequest {
        SubscribeRequest {
            session: info().id,
            subscriber: Subscriber {
                attendance: Attendance::Interactive,
                asks: AskKinds::default(),
                ui: UiSupport::default(),
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Tui,
                },
            },
            resume,
            rebind,
        }
    }

    fn key() -> CommandKey {
        CommandKey(KEY.into())
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: PROMPT.into(),
                images: Vec::new(),
            },
        }
    }

    #[test_case(None, false ; "no_resume_point_gets_prefix")]
    #[test_case(Some(EPOCH), true ; "same_epoch_replays_after_seq")]
    #[test_case(Some(OTHER_EPOCH), false ; "other_epoch_gets_prefix")]
    fn subscriber_sees_catch_up_then_live_events_until_close(epoch: Option<&str>, replayed: bool) {
        let host = FakeHost::new(info(), log());
        let resume = epoch.map(|epoch| ResumePoint {
            epoch: LogEpoch(epoch.into()),
            seq: Seq(1),
        });
        let head = Seq(2);
        let catch_up: Vec<Sequenced> = if replayed {
            log()[1..].to_vec()
        } else {
            log()
                .into_iter()
                .map(|event| Sequenced { seq: head, ..event })
                .collect()
        };
        let caught_up = sequenced(head.0, SessionEvent::ReplayComplete);
        let live = sequenced(
            3,
            SessionEvent::RunStarted {
                run: RunId(RUN.into()),
                cause: RunCause::Wake,
            },
        );
        let ended = sequenced(
            4,
            SessionEvent::SessionEnded {
                reason: EndReason::Closed,
                failure: None,
                totals: SessionTotals::default(),
            },
        );
        block_on(async {
            let subscription = host.subscribe(request(resume, None)).await.unwrap();
            assert_eq!(subscription.epoch, LogEpoch(EPOCH.into()));
            host.push(live.clone());
            host.close(info().id).await.unwrap();
            let events: Vec<Sequenced> = subscription.events.collect().await;
            let expected: Vec<Sequenced> = catch_up
                .into_iter()
                .chain([caught_up, live, ended])
                .collect();
            assert_eq!(events, expected);
        });
    }

    #[test]
    fn resent_key_gets_first_ack_and_reused_key_is_rejected() {
        let host = FakeHost::new(info(), Vec::new());
        block_on(async {
            let subscription = host.subscribe(request(None, None)).await.unwrap();
            let queued = Ok(CommandAck::Queued {
                item: QueueItemId(KEY.into()),
            });
            assert_eq!(host.send(&subscription.id, key(), prompt()).await, queued);
            assert_eq!(host.send(&subscription.id, key(), prompt()).await, queued);
            assert_eq!(
                host.send(&subscription.id, key(), Command::Reload { force: false })
                    .await,
                Err(ApiError::Rejected {
                    code: RejectCode::KeyReused,
                    message: KEY_REUSED.into(),
                })
            );
            assert_eq!(host.commands(), vec![(subscription.id.clone(), prompt())]);
        });
    }

    #[test]
    fn detach_is_final_and_ends_only_that_subscription() {
        let host = FakeHost::new(info(), Vec::new());
        block_on(async {
            let mut detached = host.subscribe(request(None, None)).await.unwrap();
            host.detach(&detached.id).await.unwrap();
            let not_subscribed = ApiError::NotSubscribed {
                subscription: detached.id.clone(),
            };
            assert_eq!(
                detached.events.next().await,
                Some(sequenced(0, SessionEvent::ReplayComplete))
            );
            assert_eq!(detached.events.next().await, None);
            assert_eq!(
                host.send(&detached.id, key(), prompt()).await,
                Err(not_subscribed.clone())
            );
            assert_eq!(host.detach(&detached.id).await, Err(not_subscribed));

            let attached = host
                .subscribe(request(None, Some(detached.id.clone())))
                .await
                .unwrap();
            assert_ne!(attached.id, detached.id);
            assert!(host.send(&attached.id, key(), prompt()).await.is_ok());
        });
    }

    #[test]
    fn rebind_takes_over_an_attached_or_dropped_subscription() {
        let host = FakeHost::new(info(), Vec::new());
        block_on(async {
            let first = host.subscribe(request(None, None)).await.unwrap();
            let rebound = host
                .subscribe(request(None, Some(first.id.clone())))
                .await
                .unwrap();
            assert_eq!(rebound.id, first.id);
            let replaced: Vec<Sequenced> = first.events.collect().await;
            assert_eq!(replaced, vec![sequenced(0, SessionEvent::ReplayComplete)]);
            assert!(host.send(&rebound.id, key(), prompt()).await.is_ok());

            drop(rebound.events);
            let reconnected = host
                .subscribe(request(None, Some(first.id.clone())))
                .await
                .unwrap();
            assert_eq!(reconnected.id, first.id);

            let stranger = SubscriptionId(STRANGER.into());
            let fresh = host
                .subscribe(request(None, Some(stranger.clone())))
                .await
                .unwrap();
            assert_ne!(fresh.id, stranger);
            assert_ne!(fresh.id, first.id);
        });
    }
}
