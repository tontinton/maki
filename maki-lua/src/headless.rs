//! What a headless driver (`maki -p`, sdk mode, ACP) owes the plugin host
//! for each session it runs: what `maki.session` answers with, the host events
//! the session's agent events map to, and running their handlers on the
//! session's behalf. Every driver feeds its sessions through here, so a
//! capability added once reaches all of them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use maki_agent::Envelope;
use maki_agent::session::{Resumed, SessionHeader, StoredSession};
use maki_providers::model::Model;
use maki_providers::{TokenUsage, settle_session};
use maki_storage::id::{MakiId, SessionRef};

use crate::EventHandle;
use crate::agent_autocmd;
use crate::api::session::SessionSnapshotFn;
use crate::api::session::{NOT_LIVE_ERR, not_live};
use crate::session_snapshot::{HeadlessSnapshot, NO_CALLING_SESSION_ERR, Provider, lock};

type Providers = Arc<Mutex<HashMap<MakiId, Provider>>>;

/// One per plugin host, installed as what `maki.session` answers from. Each
/// session answers only for its own id, so none can stand in for another, and
/// a closed one leaves nothing behind.
#[derive(Clone)]
pub struct HeadlessHost {
    handle: EventHandle,
    providers: Providers,
    /// The driver runs one session (`maki -p`, sdk mode), so an id-less ask
    /// means it even outside its callbacks. ACP runs many and has no default.
    sole: bool,
}

impl HeadlessHost {
    /// For a driver that runs one session (`maki -p`, sdk mode), so an id-less
    /// ask means it even outside its callbacks.
    pub fn sole(handle: EventHandle) -> Self {
        Self::install(handle, true)
    }

    /// For ACP, which runs many sessions on one host and has no default one.
    pub fn many(handle: EventHandle) -> Self {
        Self::install(handle, false)
    }

    fn install(handle: EventHandle, sole: bool) -> Self {
        let host = Self {
            handle,
            providers: Providers::default(),
            sole,
        };
        host.handle.install_session_snapshot(host.provider());
        host
    }

    /// Answers like the one `maki.session.read` asks.
    pub fn provider(&self) -> SessionSnapshotFn {
        let providers = Arc::clone(&self.providers);
        let sole = self.sole;
        Box::new(move |id| {
            let registered = lock(&providers);
            let provider = match id {
                Some(want) => want
                    .parse::<MakiId>()
                    .ok()
                    .and_then(|session| registered.get(&session))
                    .ok_or_else(|| not_live(want)),
                // One session ran here, so a task outliving it has nothing to
                // pass. Only a driver with many has a session to name.
                None if sole => registered
                    .values()
                    .next()
                    .ok_or_else(|| NOT_LIVE_ERR.to_owned()),
                None => Err(NO_CALLING_SESSION_ERR.to_owned()),
            }?
            .clone();
            drop(registered);
            provider()
        })
    }

    /// Answers for the opening's session until the returned guard drops.
    #[must_use = "dropping the guard unregisters the session at once"]
    pub(crate) fn register(
        &self,
        opening: &SessionOpening,
        snapshot: &HeadlessSnapshot,
        mode: impl Fn() -> &'static str + Send + Sync + 'static,
    ) -> RegisteredSession {
        let id = opening.id.id();
        let provider = snapshot.provider(opening, self.sole, mode);
        lock(&self.providers).insert(id, Arc::clone(&provider));
        RegisteredSession {
            providers: Arc::clone(&self.providers),
            id,
            provider,
        }
    }

    /// Answers for the session until the returned value drops. `mode` is a
    /// callback because sdk mode and ACP can switch between build and plan
    /// mid-run.
    #[must_use = "dropping it unregisters the session at once"]
    pub fn open(
        &self,
        opening: SessionOpening,
        mode: impl Fn() -> &'static str + Send + Sync + 'static,
    ) -> HostedSession {
        let snapshot = HeadlessSnapshot::from(&opening);
        let registered = self.register(&opening, &snapshot, mode);
        HostedSession {
            observer: SessionObserver {
                handle: self.handle.clone(),
                session: opening.id,
                snapshot,
            },
            _registered: registered,
        }
    }
}

/// What the plugin host is told about a session as its driver opens it.
pub struct SessionOpening {
    pub id: SessionRef,
    /// Model spec (`provider/id`), until a turn publishes the one it runs.
    pub model: String,
    /// Where the driver's tools run. A resumed session keeps the cwd it was
    /// stored with, so this and the stored one can differ.
    pub cwd: String,
    pub context_window: u32,
    /// What the session spent before this process opened it.
    pub usage: TokenUsage,
    pub context_size: u32,
    /// What that spend billed, `None` on an unpriced model.
    pub cost: Option<f64>,
    /// What the stored session carried (title, mode, thinking, fast). `None`
    /// for a new one.
    pub stored: Option<SessionHeader>,
}

impl SessionOpening {
    /// Prices what a resumed session spent before against `model`, so `usage`
    /// and `cost` start from the same restored session.
    pub fn new(resumed: &Resumed, model: &Model, cwd: &str) -> Self {
        let (usage, cost) = resumed.session.as_ref().map_or_else(
            || (TokenUsage::default(), None),
            |session| {
                // A copy: settling fills estimates the run must not save back.
                let mut by_model = session.usage_by_spec().clone();
                let cost = settle_session(&session.token_usage, &mut by_model, model, false);
                (session.token_usage, cost)
            },
        );
        Self {
            id: resumed.id.clone(),
            model: model.spec(),
            cwd: cwd.to_owned(),
            context_window: model.context_window,
            usage,
            context_size: resumed.context_size,
            cost,
            stored: resumed.session.as_ref().map(SessionHeader::of),
        }
    }

    /// What a read says before the session publishes a header of its own,
    /// which it only does once its provider connected.
    pub(crate) fn header(&self) -> SessionHeader {
        SessionHeader {
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            usage: self.usage,
            context_size: self.context_size,
            ..self
                .stored
                .clone()
                .unwrap_or_else(|| SessionHeader::of(&StoredSession::new("", "")))
        }
    }
}

/// Unregisters on drop, so every way a session ends drops it. A reload that
/// registered again first keeps its own entry.
pub(crate) struct RegisteredSession {
    providers: Providers,
    id: MakiId,
    provider: Provider,
}

impl Drop for RegisteredSession {
    fn drop(&mut self) {
        let mut providers = lock(&self.providers);
        if providers
            .get(&self.id)
            .is_some_and(|live| Arc::ptr_eq(live, &self.provider))
        {
            providers.remove(&self.id);
        }
    }
}

/// A session the plugin host answers for.
pub struct HostedSession {
    observer: SessionObserver,
    _registered: RegisteredSession,
}

impl HostedSession {
    /// For a pump that runs apart from what holds the session open.
    pub fn observer(&self) -> SessionObserver {
        self.observer.clone()
    }
}

#[derive(Clone)]
pub struct SessionObserver {
    handle: EventHandle,
    session: SessionRef,
    snapshot: HeadlessSnapshot,
}

impl SessionObserver {
    /// Hand it every envelope of the session's stream, subagents' included,
    /// in order. Folded in before the host events fire, so a `TurnEnd`
    /// handler reads the finished turn.
    pub fn observe(&self, envelope: &Envelope) {
        self.snapshot.observe(envelope);
        agent_autocmd::dispatch(&self.handle, &self.session, envelope);
    }

    #[doc(hidden)]
    pub fn disconnected_for_test(session: SessionRef) -> Self {
        Self {
            handle: EventHandle::disconnected_for_test(),
            session,
            snapshot: HeadlessSnapshot::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use maki_agent::session::StoredSession;
    use maki_storage::sessions::StoredTokenUsage;

    use super::*;

    const SPEC: &str = "anthropic/claude-sonnet-4-5";
    const RECORDED_COST: f64 = 3.0;
    const CWD: &str = "/work";

    #[test]
    fn a_resumed_opening_starts_from_the_bill_it_recorded() {
        let model = Model::from_spec(SPEC).expect("a shipped model");
        let mut session = StoredSession::new(SPEC, "/work");
        session.token_usage = TokenUsage {
            input: 1_000,
            ..Default::default()
        };
        session.add_model_usage(
            &model.id,
            model.provider.as_ref(),
            StoredTokenUsage {
                input: 1_000,
                cost: Some(RECORDED_COST),
                ..Default::default()
            },
        );
        let resumed = Resumed::stored(SessionRef::generate(), session);

        let opening = SessionOpening::new(&resumed, &model, CWD);

        assert_eq!(opening.cost, Some(RECORDED_COST));
        assert_eq!(opening.usage.input, 1_000);
    }

    #[test]
    fn a_new_opening_has_spent_nothing() {
        let model = Model::from_spec(SPEC).expect("a shipped model");
        let resumed = Resumed::empty(SessionRef::generate());

        let opening = SessionOpening::new(&resumed, &model, CWD);

        assert_eq!(opening.cost, None);
        assert_eq!(opening.usage, TokenUsage::default());
    }
}
