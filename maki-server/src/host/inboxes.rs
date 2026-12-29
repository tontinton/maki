//! Where the session's running subagents take the messages typed for them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use maki_agent::{SessionControl, SubagentInfo};
use maki_providers::RequestOptions;

/// Each subagent's inbox, by the call that opened it, as its stamped events name it.
/// The driver keeps them, and a frontend in this process shows what waits in one.
#[derive(Clone, Default)]
pub(super) struct Inboxes(Arc<Mutex<HashMap<String, Inbox>>>);

/// An inbox and the settings its messages run under. Weak, so a subagent that ended is
/// not kept alive for its inbox.
struct Inbox {
    control: Weak<SessionControl>,
    opts: Option<RequestOptions>,
}

impl Inboxes {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Inbox>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every event of a subagent names its control, so the first one keeps it and a
    /// later stamp fills in the settings the first lacked. Runs per event, so a known
    /// inbox costs no allocation.
    pub(super) fn note(&self, info: &SubagentInfo) {
        let mut inboxes = self.lock();
        if let Some(inbox) = inboxes.get_mut(&info.parent_tool_use_id)
            && Weak::as_ptr(&inbox.control) == Arc::as_ptr(&info.control)
        {
            inbox.opts = info.opts.or(inbox.opts);
            return;
        }
        inboxes.retain(|_, inbox| inbox.control.strong_count() > 0);
        inboxes.insert(
            info.parent_tool_use_id.clone(),
            Inbox {
                control: Arc::downgrade(&info.control),
                opts: info.opts,
            },
        );
    }

    /// Of the subagent `call` opened, with its settings. `None` once that is gone.
    pub(super) fn get(&self, call: &str) -> Option<(Arc<SessionControl>, Option<RequestOptions>)> {
        let inboxes = self.lock();
        let inbox = inboxes.get(call)?;
        Some((inbox.control.upgrade()?, inbox.opts))
    }
}
