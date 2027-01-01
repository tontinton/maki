//! What the user has to hear of his host in words: what another client did, and what became of
//! a command that the host refused or that never got there.

use maki_protocol::{
    ApiError, DropReason, Mode, QueueItemId, Sequenced, SessionConfig, SessionEvent, SessionView,
    SubscriptionId,
};

use super::host::{End, HostUpdate};
use super::shared_queue::{Asked, TabQueue, name_of};

pub(crate) const DROPPED: &str = "Not sent";
const UNRUN: &str = "The session ended before this was seen to run";
/// Why nobody knows what became of a command.
pub(super) const HOST_RESTARTED: &str =
    "the host restarted before it answered, so the command may have run";
pub(super) const DROPPED_ON: &str = "dropped on";
const STOP: &str = "The stop";
const ANSWER: &str = "The answer";
const MAY_BE_LOST: &str = "may not have reached the host";
const CHANGED_ON: &str = "changed on";
pub(super) const ANOTHER_CLIENT: &str = "another client";
/// As the panel says it, behind "sent on".
pub(super) const A_PLUGIN: &str = "behalf of a plugin";
const ON: &str = "on";
const OFF: &str = "off";
const DEFAULT: &str = "default";
const PLAN: &str = "plan";
const BUILD: &str = "build";
const THINKING: &str = "thinking";
const FAST: &str = "fast";
const YOLO: &str = "yolo";
const WORKFLOW: &str = "workflow";
const CONTEXT: &str = "context";
const SETTINGS_SEPARATOR: &str = ", ";

impl TabQueue {
    /// What the user has to hear of `update`, also if no screen is left to show the rest.
    /// `told` is the fold as it is ahead of that.
    pub(crate) fn notes(&self, update: &HostUpdate, told: &SessionView) -> Vec<String> {
        match update {
            HostUpdate::Session(event) => Vec::from_iter(self.note_of(event, told)),
            HostUpdate::Answered(asked, Err(error)) => {
                Vec::from_iter(self.refusal(asked, error, told))
            }
            HostUpdate::Over(end) => {
                let gone = self.gone_with(*end, told).into_iter();
                gone.map(|(_, note)| note).collect()
            }
            _ => Vec::new(),
        }
    }

    /// What of an event the user has to hear beside what it draws.
    pub(crate) fn note_of(&self, told: &Sequenced, before: &SessionView) -> Option<String> {
        if told.origin.is_some() {
            return None;
        }
        let by = told.by.as_ref();
        match &told.event {
            SessionEvent::ItemDropped { item, reason } => {
                let why = match reason {
                    DropReason::SessionEnded => return None,
                    DropReason::Failed { message } => Some(message.clone()),
                    _ => {
                        let client = self.elsewhere(by, before);
                        client.map(|client| format!("{DROPPED_ON} {client}"))
                    }
                };
                self.drop_note(item, why.as_deref(), before)
            }
            SessionEvent::Config { config } => {
                let client = self.elsewhere(by, before)?;
                let changed = changed_settings(before.config.as_ref(), config);
                // One that touched nothing, like a reconnect, says nothing.
                (!changed.is_empty()).then(|| format!("{changed} {CHANGED_ON} {client}"))
            }
            // The one notice a command of the tab causes: a rewind the agent skipped.
            SessionEvent::Notice { text } if self.is_own(by) => Some(text.clone()),
            _ => None,
        }
    }

    /// The other client that `by` names, as it is attached. A plugin is none.
    pub(crate) fn elsewhere<'a>(
        &self,
        by: Option<&SubscriptionId>,
        told: &'a SessionView,
    ) -> Option<&'a str> {
        let by = by.filter(|by| !by.is_plugins() && !self.is_own(Some(by)))?;
        Some(name_of(by, told))
    }

    /// `None` unless the tab still waits on `item`.
    fn drop_note(
        &self,
        item: &QueueItemId,
        why: Option<&str>,
        told: &SessionView,
    ) -> Option<String> {
        let text = self.waiting(item, told)?;
        Some(match why {
            Some(why) => format!("{DROPPED} ({why}): {text}"),
            None => format!("{DROPPED}: {text}"),
        })
    }

    /// What the user has to hear as nobody took what the tab `asked`.
    pub(crate) fn refusal(
        &self,
        asked: &Asked,
        error: &ApiError,
        told: &SessionView,
    ) -> Option<String> {
        let is_lost = is_of_the_link(error);
        let has_ended = matches!(error, ApiError::Ended { .. });
        match asked {
            Asked::Nothing | Asked::Btw(_) | Asked::Plan(_) | Asked::Move(_) | Asked::Ui(_) => None,
            Asked::Item(_) | Asked::Cwd if has_ended => None,
            Asked::Item(item) => {
                let is_gone = !is_lost || self.is_unsent(item, told);
                let note = || self.drop_note(item, Some(&in_full(error)), told);
                is_gone.then(note).flatten()
            }
            // The status bar says that the link is lost, and the user can ask again.
            Asked::Quota | Asked::Models if is_lost => None,
            Asked::Change(_)
            | Asked::McpToggle
            | Asked::Rules
            | Asked::Quota
            | Asked::Models
            | Asked::Rewind(_)
            | Asked::Cwd => Some(in_full(error)),
            Asked::SubagentSend { .. } => Some(in_short(error)),
            Asked::Shell { line, .. } => Some(format!("{line}: {}", in_short(error))),
            Asked::Answer => is_lost.then(|| lost(ANSWER, error)),
            Asked::Stop => is_lost.then(|| lost(STOP, error)),
        }
    }

    /// What no run takes any more as the tab hears its last word, with what to say of it.
    pub(crate) fn gone_with(&self, end: End, told: &SessionView) -> Vec<(QueueItemId, String)> {
        let (gone, why) = match end {
            End::Tab => return Vec::new(),
            End::Session => (self.unrun(told), UNRUN.to_owned()),
            // A compaction that ran leaves no message to know it by.
            End::Host => (
                self.compactions(told),
                format!("{DROPPED} ({HOST_RESTARTED})"),
            ),
        };
        let gone = gone.into_iter();
        gone.map(|(item, text)| (item, format!("{why}: {text}")))
            .collect()
    }
}

/// Nobody can tell whether `what` got to the host.
fn lost(what: &str, why: &ApiError) -> String {
    format!("{what} {MAY_BE_LOST}: {}", in_full(why))
}

/// Whether the way to the host refused it, and not the host. No session of this process
/// has such a way.
pub(crate) fn is_of_the_link(error: &ApiError) -> bool {
    matches!(error, ApiError::Transport { .. })
}

pub(crate) fn in_full(error: &ApiError) -> String {
    match error {
        ApiError::Transport { message } => message.clone(),
        _ => error.to_string(),
    }
}

/// A rejection's own message, without the prefix the error adds.
pub(crate) fn in_short(error: &ApiError) -> String {
    match error {
        ApiError::Rejected { message, .. } => message.clone(),
        _ => in_full(error),
    }
}

/// What a change from `old` to `new` touched, so a change made elsewhere
/// reads at a glance.
fn changed_settings(old: Option<&SessionConfig>, new: &SessionConfig) -> String {
    let before = old.map(described);
    described(new)
        .into_iter()
        .enumerate()
        .filter(|(at, now)| before.as_ref().is_none_or(|before| before[*at] != *now))
        .map(|(_, now)| now)
        .collect::<Vec<_>>()
        .join(SETTINGS_SEPARATOR)
}

/// Each setting the way the status bar names it.
fn described(config: &SessionConfig) -> [String; 7] {
    let toggle = |on: bool| if on { ON } else { OFF };
    let mode = match config.mode {
        Mode::Plan { .. } => PLAN,
        Mode::Build => BUILD,
    };
    let window = config
        .context_window
        .map_or_else(|| DEFAULT.to_owned(), |tokens| tokens.to_string());
    [
        config.model.clone(),
        mode.to_owned(),
        format!(
            "{THINKING} {}",
            config.thinking.as_deref().unwrap_or(DEFAULT)
        ),
        format!("{FAST} {}", toggle(config.fast)),
        format!("{YOLO} {}", toggle(config.yolo)),
        format!("{WORKFLOW} {}", toggle(config.workflow)),
        format!("{CONTEXT} {window}"),
    ]
}

#[cfg(test)]
mod tests {
    use maki_protocol::{AttachedClient, RejectCode, SessionId};
    use test_case::test_case;

    use super::*;
    use crate::agent::shared_queue::tests::queue_alone;
    use crate::agent::tui_subscriber;

    const OWN: &str = "sub-own";
    const OTHER: &str = "sub-other";
    const GONE: &str = "sub-gone";
    const PHONE: &str = "phone";
    const CHILD: &str = "child-1";
    const NOT_RUNNING: &str = "subagent not running";
    const MODEL: &str = "anthropic/claude-opus-4-6";
    const OTHER_MODEL: &str = "openai/gpt-5";
    const CAP: u32 = 50_000;

    fn settings() -> SessionConfig {
        SessionConfig {
            model: MODEL.into(),
            mode: Mode::Build,
            thinking: None,
            thinking_picked: false,
            fast: false,
            yolo: false,
            workflow: false,
            context_window: None,
        }
    }

    /// A notice names only what the other client changed.
    #[test_case(SessionConfig { model: OTHER_MODEL.into(), ..settings() }, OTHER_MODEL ; "a_model_switch")]
    #[test_case(SessionConfig { fast: true, context_window: Some(CAP), ..settings() }, "fast on, context 50000" ; "two_settings")]
    #[test_case(settings(), "" ; "nothing")]
    fn a_change_names_what_it_touched(new: SessionConfig, expected: &str) {
        assert_eq!(changed_settings(Some(&settings()), &new), expected);
    }

    /// What was done elsewhere names the client that did it, as it was attached. What the
    /// tab itself did, or the host, names nobody.
    #[test_case(Some(OTHER), Some(PHONE) ; "another_attached_client")]
    #[test_case(Some(GONE), Some(ANOTHER_CLIENT) ; "a_client_that_left")]
    #[test_case(Some(OWN), None ; "the_tab_itself")]
    #[test_case(None, None ; "the_host")]
    fn what_was_done_elsewhere_names_its_client(by: Option<&str>, expected: Option<&str>) {
        let (tab, _takes) = queue_alone();
        tab.subscribed(SubscriptionId(OWN.into()));
        let mut subscriber = tui_subscriber();
        subscriber.client.name = PHONE.into();
        let told = SessionView {
            clients: vec![AttachedClient {
                subscription: SubscriptionId(OTHER.into()),
                subscriber,
            }],
            ..SessionView::default()
        };
        let by = by.map(|by| SubscriptionId(by.into()));

        assert_eq!(tab.elsewhere(by.as_ref(), &told), expected);
    }

    /// A refused message says why in the host's own words, without the
    /// prefix every rejection carries. Any other refusal says what failed.
    #[test]
    fn a_refused_message_says_why() {
        let rejected = ApiError::Rejected {
            code: RejectCode::NotRunning,
            message: NOT_RUNNING.into(),
        };
        let ended = ApiError::Ended {
            session: SessionId(CHILD.into()),
        };

        assert_eq!(in_short(&rejected), NOT_RUNNING);
        assert!(in_short(&ended).contains(CHILD));
    }
}
