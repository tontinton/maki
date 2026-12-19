//! Plugin UI between the plugin host and a host's subscribers (decision 23).
//!
//! Plugins publish through a [`UiHub`]. A request goes to the subscription
//! that caused it, or to every subscriber, on their streams and never into
//! a log. The lists (keymaps, hints, commands) are session state, so each
//! session's driver folds the latest into its own log. A client's input
//! reaches [`UiEvents`] with the subscription that sent it.
//!
//! Nothing here holds the Lua VM, and no lock is held across a call out, so
//! a hub may be dropped anywhere, a Lua collector sweep included.

use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use maki_protocol::{
    CommandInfo, Hint, Keymap, Segment, SubscriptionId, UiCallId, UiEvent, UiRequest,
};
use tokio::sync::mpsc::UnboundedSender;
use tracing::debug;

use super::{Registry, Request};

/// Where subscribers' input to plugin UI goes: the plugin host.
pub trait UiEvents: Send + Sync {
    /// The UI `event` causes goes to `from` alone. `None` is the host
    /// itself, refusing a call that no client it reached can answer.
    fn event(&self, from: Option<&SubscriptionId>, event: UiEvent);
}

/// The plugin UI a host serves.
#[derive(Clone)]
pub struct PluginUi {
    pub events: Arc<dyn UiEvents>,
    pub hub: UiHub,
}

/// What plugins publish for subscribers. One host binds it as it starts.
/// A request made before that, or for a subscription no live session has,
/// reaches nobody: a call among them is refused, as the host binds or at
/// once. The lists are kept, so a session that starts later starts with
/// them.
#[derive(Clone, Default)]
pub struct UiHub(Arc<Mutex<Hub>>);

#[derive(Default)]
struct Hub {
    lists: PluginLists,
    registry: Weak<Registry>,
    /// Weak, since the plugin host behind it may hold this hub.
    events: Option<Weak<dyn UiEvents>>,
    /// Made before any host bound, so nobody could refuse them yet.
    unbound_calls: Vec<UiCallId>,
}

/// The plugins' lists as they are now. Process-wide: a driver keeps the
/// hints of other sessions out of its own log.
#[derive(Clone, Default)]
pub(super) struct PluginLists {
    pub(super) keymaps: Vec<Keymap>,
    pub(super) hints: Vec<Hint>,
    pub(super) segments: Vec<Segment>,
    pub(super) commands: Vec<CommandInfo>,
}

/// A call on its way to the clients it may reach. Every session it goes to
/// holds a share. When the last share goes and no client that answers calls
/// got it, the call is refused, so its caller never waits on clients that
/// cannot answer. A session that ended before it looked lets go too.
pub(super) struct CallHold {
    call: UiCallId,
    asked: Option<SubscriptionId>,
    events: Weak<dyn UiEvents>,
    delivered: AtomicBool,
}

impl CallHold {
    pub(super) fn delivered(&self) {
        self.delivered.store(true, Ordering::Relaxed);
    }
}

impl Drop for CallHold {
    fn drop(&mut self) {
        if !*self.delivered.get_mut() {
            refuse(&self.events, self.asked.as_ref(), self.call);
        }
    }
}

impl UiHub {
    /// `to` is the subscription whose keystroke, command or reply caused
    /// it. `None` is UI nobody caused, for every subscriber of every
    /// session. Each session's driver delivers its requests in the order
    /// they were made here. A call no client it reaches can answer is
    /// refused through [`UiEvents`] once every session had its look, or at
    /// once by the host itself when no live session is there to look.
    pub fn request(&self, to: Option<SubscriptionId>, request: UiRequest) {
        let (registry, events) = {
            let mut hub = self.hub();
            let Some(events) = hub.events.clone() else {
                hub.unbound_calls.extend(request.call());
                return;
            };
            (hub.registry.upgrade(), events)
        };
        let sessions = registry.map_or_else(Vec::new, |registry| reaching(&registry, to.as_ref()));
        if sessions.is_empty() {
            if let Some(call) = request.call() {
                refuse(&events, None, call);
            }
            return;
        }
        let call = request.call().map(|call| {
            Arc::new(CallHold {
                call,
                asked: to.clone(),
                events,
                delivered: AtomicBool::new(false),
            })
        });
        for requests in sessions {
            let to = to.clone();
            let request = Box::new(request.clone());
            let call = call.clone();
            let _ = requests.send(Request::Ui { to, request, call });
        }
    }

    /// Every plugin binding, newest first.
    pub fn keymaps(&self, keymaps: Vec<Keymap>) {
        self.change(|lists| lists.keymaps = keymaps);
    }

    pub fn hints(&self, hints: Vec<Hint>, segments: Vec<Segment>) {
        self.change(|lists| {
            lists.hints = hints;
            lists.segments = segments;
        });
    }

    /// Every plugin command, named after the `/` as the catalog names them.
    pub fn commands(&self, commands: Vec<CommandInfo>) {
        self.change(|lists| lists.commands = commands);
    }

    pub(super) fn lists(&self) -> PluginLists {
        self.hub().lists.clone()
    }

    /// Refuses the calls made before it, outside the lock, since refusing
    /// may publish again.
    pub(super) fn bind(&self, registry: Weak<Registry>, events: Weak<dyn UiEvents>) {
        let unbound_calls = {
            let mut hub = self.hub();
            hub.registry = registry;
            hub.events = Some(events.clone());
            mem::take(&mut hub.unbound_calls)
        };
        for call in unbound_calls {
            refuse(&events, None, call);
        }
    }

    /// Stored before any driver hears of it. A session registers before its
    /// driver reads the lists, so one that starts in between either reads
    /// the change or hears of it.
    fn change(&self, edit: impl FnOnce(&mut PluginLists)) {
        let registry = {
            let mut hub = self.hub();
            edit(&mut hub.lists);
            hub.registry.upgrade()
        };
        let Some(registry) = registry else {
            return;
        };
        for hosted in registry.sessions().values() {
            let _ = hosted.requests.send(Request::PluginLists);
        }
    }

    fn hub(&self) -> MutexGuard<'_, Hub> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `from` is who the call was asked of, or `None` for the host itself.
fn refuse(events: &Weak<dyn UiEvents>, from: Option<&SubscriptionId>, call: UiCallId) {
    if let Some(events) = events.upgrade() {
        debug!(
            call = call.0,
            ?from,
            "ui call refused: no client can answer it"
        );
        events.event(from, UiEvent::Dropped { call });
    }
}

/// The live drivers `to`'s UI goes to: its session's, or every session's
/// for `None`. Collected so no registry lock is held while a refused call
/// calls out.
fn reaching(registry: &Registry, to: Option<&SubscriptionId>) -> Vec<UnboundedSender<Request>> {
    let session = to.map(|client| registry.subscriptions().get(client).cloned());
    let sessions = registry.sessions();
    match session {
        None => sessions
            .values()
            .filter(|hosted| hosted.live())
            .map(|hosted| hosted.requests.clone())
            .collect(),
        Some(session) => session
            .and_then(|session| sessions.get(&session))
            .filter(|hosted| hosted.live())
            .map(|hosted| hosted.requests.clone())
            .into_iter()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use maki_protocol::{SubscriptionId, UiCallId, UiEvent, UiRequest};
    use test_case::test_case;

    use super::{Registry, UiEvents, UiHub};

    const CALL: UiCallId = UiCallId(7);
    const EDITED: &str = "notes.md";
    const STRANGER: &str = "sub-of-no-session";
    const NOT_REFUSED: &str = "a call nobody could answer was not refused by the host";

    #[derive(Default)]
    struct Recorded(Mutex<Vec<(Option<SubscriptionId>, UiEvent)>>);

    impl UiEvents for Recorded {
        fn event(&self, from: Option<&SubscriptionId>, event: UiEvent) {
            self.0.lock().unwrap().push((from.cloned(), event));
        }
    }

    #[derive(PartialEq)]
    enum Binding {
        MadeBefore,
        NoSession,
        HostGone,
    }

    #[test_case(Binding::MadeBefore, None ; "made_before_the_host_binds")]
    #[test_case(Binding::NoSession, None ; "broadcast_with_no_session")]
    #[test_case(Binding::NoSession, Some(STRANGER) ; "to_a_subscription_no_session_has")]
    #[test_case(Binding::HostGone, None ; "after_the_host_is_gone")]
    fn a_call_no_session_can_take_is_refused_by_the_host(binding: Binding, to: Option<&str>) {
        let hub = UiHub::default();
        let events = Arc::new(Recorded::default());
        let shared: Arc<dyn UiEvents> = events.clone();
        let weak_events = Arc::downgrade(&shared);
        let registry = Arc::new(Registry::default());
        let to = to.map(|id| SubscriptionId(id.into()));
        let editor = UiRequest::OpenEditor {
            call: CALL,
            path: EDITED.into(),
        };

        if binding == Binding::MadeBefore {
            hub.request(to.clone(), editor.clone());
        }
        hub.bind(Arc::downgrade(&registry), weak_events);
        if binding == Binding::HostGone {
            drop(registry);
        }
        if binding != Binding::MadeBefore {
            hub.request(to, editor);
        }

        assert_eq!(
            *events.0.lock().unwrap(),
            vec![(None, UiEvent::Dropped { call: CALL })],
            "{NOT_REFUSED}"
        );
    }
}
