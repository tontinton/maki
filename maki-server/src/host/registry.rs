//! Which sessions and subscriptions a host serves.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use maki_protocol::{SessionId, SubscriptionId};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::WeakUnboundedSender;
use tokio::sync::watch;

use super::hosted::{Hosted, Request};
use super::terminal::Terminals;
use crate::services::rules::SavedRules;

/// Which sessions and subscriptions a host serves. Each driver removes its
/// own entries, so `sessions` and `subscriptions` hold only what is live.
#[derive(Default)]
pub(super) struct Registry {
    pub(super) sessions: Mutex<HashMap<MakiId, Hosted>>,
    pub(super) subscriptions: Mutex<HashMap<SubscriptionId, SessionId>>,
    pub(super) rules: Arc<SavedRules>,
    /// Each goes with the subscription it is of.
    pub(super) terminals: Terminals,
    /// The session a client looked at last, or the one of [`LocalHost::runs_only`]. A plugin
    /// that names none means this one.
    pub(super) looked_at: watch::Sender<Option<MakiId>>,
    /// Sessions without a message that a plugin made. The file is only there for whoever
    /// opens it, or the listings would offer a dead entry.
    pub(super) blanks: Mutex<HashSet<MakiId>>,
}

impl Registry {
    pub(super) fn sessions(&self) -> MutexGuard<'_, HashMap<MakiId, Hosted>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn subscriptions(&self) -> MutexGuard<'_, HashMap<SubscriptionId, SessionId>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn live(&self) -> Vec<MakiId> {
        self.sessions().keys().copied().collect()
    }

    pub(super) fn find(&self, id: MakiId) -> Option<Hosted> {
        self.sessions().get(&id).cloned()
    }

    pub(super) fn name_of(&self, id: MakiId) -> SessionId {
        let live = self.find(id).map(|hosted| hosted.name);
        live.unwrap_or_else(|| SessionId(id.to_string()))
    }

    pub(super) fn looked_at(&self) -> Option<MakiId> {
        *self.looked_at.borrow()
    }

    pub(super) fn blanks(&self) -> MutexGuard<'_, HashSet<MakiId>> {
        self.blanks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A driver's hold on its own registry entries. Weak, so a dropped host
/// still drops every sender, which ends its sessions.
pub(super) struct Registration {
    pub(super) registry: Weak<Registry>,
    /// Tells this driver's session entry from one opened under the same id
    /// after it.
    pub(super) requests: WeakUnboundedSender<Request>,
}

impl Registration {
    pub(super) fn saved_rules(&self) -> Arc<SavedRules> {
        let registry = self.registry.upgrade();
        registry.map_or_else(Arc::default, |registry| Arc::clone(&registry.rules))
    }

    pub(super) fn looked_at(&self) -> Option<MakiId> {
        self.registry.upgrade()?.looked_at()
    }

    /// The sessions of the process.
    pub(super) fn live(&self) -> Vec<MakiId> {
        let registry = self.registry.upgrade();
        registry.map_or_else(Vec::new, |registry| registry.live())
    }

    pub(super) fn subscribed(&self, session: &SessionId, subscription: &SubscriptionId) {
        if let Some(registry) = self.registry.upgrade() {
            registry
                .subscriptions()
                .insert(subscription.clone(), session.clone());
        }
    }

    pub(super) fn unsubscribed(&self, subscription: &SubscriptionId) {
        if let Some(registry) = self.registry.upgrade() {
            registry.subscriptions().remove(subscription);
            registry.terminals.hang_up(subscription);
        }
    }

    /// The session and its subscriptions leave before the log tells the end,
    /// so a client told it ended never finds it live.
    pub(super) fn ended<'a>(&self, subscriptions: impl IntoIterator<Item = &'a SubscriptionId>) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        {
            let mut registered = registry.subscriptions();
            for subscription in subscriptions {
                registered.remove(subscription);
                registry.terminals.hang_up(subscription);
            }
        }
        if let Some(own) = self.requests.upgrade() {
            let mut sessions = registry.sessions();
            sessions.retain(|_, hosted| !hosted.requests.same_channel(&own));
        }
    }
}
