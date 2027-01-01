//! Where the session's running subagents take the messages typed for them.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use maki_agent::{SessionControl, SubagentInfo};
use maki_providers::RequestOptions;

/// Each subagent's inbox, by the call that opened it, as its stamped events name it.
#[derive(Default)]
pub(super) struct Inboxes(HashMap<String, Inbox>);

/// An inbox and the settings its messages run under. Weak, so a subagent that ended is
/// not kept alive for its inbox.
struct Inbox {
    control: Weak<SessionControl>,
    opts: Option<RequestOptions>,
}

impl Inboxes {
    /// Every event of a subagent names its control, so the first one keeps it and a
    /// later stamp fills in the settings the first lacked. Runs per event, so a known
    /// inbox costs no allocation.
    pub(super) fn note(&mut self, info: &SubagentInfo) {
        if let Some(inbox) = self.0.get_mut(&info.parent_tool_use_id)
            && Weak::as_ptr(&inbox.control) == Arc::as_ptr(&info.control)
        {
            inbox.opts = info.opts.or(inbox.opts);
            return;
        }
        self.0.retain(|_, inbox| inbox.control.strong_count() > 0);
        self.0.insert(
            info.parent_tool_use_id.clone(),
            Inbox {
                control: Arc::downgrade(&info.control),
                opts: info.opts,
            },
        );
    }

    /// Of the subagent `call` opened, with its settings. `None` once that is gone.
    pub(super) fn get(&self, call: &str) -> Option<(Arc<SessionControl>, Option<RequestOptions>)> {
        let inbox = self.0.get(call)?;
        Some((inbox.control.upgrade()?, inbox.opts))
    }

    /// Drops the message `name` that waits in one of them. `false` if none has it.
    pub(super) fn take_back(&self, name: &str) -> bool {
        let mut controls = self.0.values().filter_map(|inbox| inbox.control.upgrade());
        controls.any(|control| control.take_back(name))
    }
}
