//! The tab's view of its session's settings. The host has the truth: the
//! tab shows the host's settings with its own changes laid over them, each
//! until the host shows it or refuses it. So two clients editing at once
//! never undo each other, and a refusal takes back only what it refused.
//!
//! The draft the tab only says, and only when it changed in the tab itself. It
//! never answers what another client set, or two tabs on one session would answer
//! each other for good.

use std::mem;
use std::time::Duration;

use maki_protocol::{Command, CommandKey, ConfigChange, Draft, SessionConfig, SessionView};
use tokio::time::Instant;

/// The shortest gap between two drafts, so a fast typist costs a few events a
/// second and not one per key.
pub(crate) const DRAFT_GAP: Duration = Duration::from_millis(200);
/// Each draft goes into the host's log as a whole, so a large one waits longer for the
/// next, or a few would push out all else.
const DRAFT_BYTES_PER_MS: usize = 128;
/// A crash takes no more of a draft than this, however large it is.
const MAX_DRAFT_GAP: Duration = Duration::from_secs(3);

/// The draft the host told.
pub(crate) fn told_draft(view: &SessionView) -> Draft {
    Draft {
        text: view.draft.clone(),
        writers: view.draft_writers,
    }
}

/// What the tab said last.
pub(crate) struct Said {
    draft: Draft,
    /// What the host told of a draft since, which can be that of another client.
    told: Option<String>,
    drafted_at: Option<Instant>,
    holds_wakes: bool,
}

impl Said {
    /// The host goes on from the `draft` the session has.
    pub(super) fn starting(draft: Draft) -> Self {
        Self {
            draft,
            told: None,
            drafted_at: None,
            holds_wakes: false,
        }
    }

    /// Says `draft` if it changed in the tab since the last one. It waits until that
    /// one is `draft_gap` old, or longer after a large one. Without a gap it goes at
    /// once.
    pub(super) fn news(&mut self, draft: Draft, draft_gap: Duration) -> Option<Command> {
        let weight = Duration::from_millis((self.draft.text.len() / DRAFT_BYTES_PER_MS) as u64);
        let may_go = |at: Instant| {
            draft_gap.is_zero() || at.elapsed() >= draft_gap.max(weight.min(MAX_DRAFT_GAP))
        };
        if self.draft == draft || !self.drafted_at.is_none_or(may_go) {
            return None;
        }
        let said = Command::SetDraft {
            text: draft.text.clone(),
            writers: draft.writers,
        };
        self.draft = draft;
        self.told = None;
        self.drafted_at = Some(Instant::now());
        Some(said)
    }

    /// The host told the draft `text`, whoever said it.
    pub(super) fn heard(&mut self, text: &str) {
        self.told = Some(text.to_owned());
    }

    /// Whether the host let go of what the tab said for the draft of another client.
    pub(super) fn is_overwritten(&self) -> bool {
        let told = self.told.as_ref();
        told.is_some_and(|told| !told.contains(&self.draft.text))
    }

    /// Whether that is news to the host.
    pub(super) fn holds_wakes(&mut self, on: bool) -> bool {
        mem::replace(&mut self.holds_wakes, on) != on
    }
}

/// A change the tab sent that the host neither shows nor answered yet.
struct Pending {
    change: ConfigChange,
    key: CommandKey,
}

pub(super) struct Settings {
    /// What the host announced last.
    host: SessionConfig,
    /// Oldest first, so the last one of a setting is what the tab shows.
    pending: Vec<Pending>,
}

impl Settings {
    pub(super) fn new(config: SessionConfig) -> Self {
        Self {
            host: config,
            pending: Vec::new(),
        }
    }

    /// The tab sends `change` as the command `key`.
    pub(super) fn sent(&mut self, change: &ConfigChange, key: &CommandKey) {
        self.pending.push(Pending {
            change: change.clone(),
            key: key.clone(),
        });
    }

    /// The host's settings, whoever changed them. It takes the changes of a setting in order, so
    /// they can show only the oldest one of each. A user who toggles one back and forth has the
    /// same change on its way twice.
    pub(super) fn announced(&mut self, config: SessionConfig) {
        let mut settings = Vec::new();
        self.pending.retain(|Pending { change, .. }| {
            let setting = mem::discriminant(change);
            let is_oldest = !settings.contains(&setting);
            settings.push(setting);
            !(is_oldest && shows(&config, change))
        });
        self.host = config;
    }

    /// The host answered the command `key`. Its change is no longer pending
    /// either way: the host announces what a command changed before it
    /// answers, so an accepted one is in `host` already.
    pub(super) fn settled(&mut self, key: &CommandKey) {
        self.pending.retain(|pending| pending.key != *key);
    }

    pub(super) fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// What the tab shows: the host's settings under its pending changes.
    pub(super) fn shown(&self) -> SessionConfig {
        let mut shown = self.host.clone();
        for pending in &self.pending {
            apply_change(&mut shown, &pending.change);
        }
        shown
    }
}

fn shows(config: &SessionConfig, change: &ConfigChange) -> bool {
    match change {
        ConfigChange::Model { model } => config.model == *model,
        ConfigChange::Mode { mode } => config.mode == *mode,
        ConfigChange::Thinking { thinking } => config.thinking == *thinking,
        ConfigChange::Fast { on } => config.fast == *on,
        ConfigChange::Yolo { on } => config.yolo == *on,
        ConfigChange::Workflow { on } => config.workflow == *on,
        ConfigChange::ContextWindow { tokens } => config.context_window == *tokens,
    }
}

pub(crate) fn apply_change(config: &mut SessionConfig, change: &ConfigChange) {
    match change {
        ConfigChange::Model { model } => config.model.clone_from(model),
        ConfigChange::Mode { mode } => config.mode = mode.clone(),
        ConfigChange::Thinking { thinking } => {
            config.thinking.clone_from(thinking);
            config.thinking_picked = thinking.is_some();
        }
        ConfigChange::Fast { on } => config.fast = *on,
        ConfigChange::Yolo { on } => config.yolo = *on,
        ConfigChange::Workflow { on } => config.workflow = *on,
        ConfigChange::ContextWindow { tokens } => config.context_window = *tokens,
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::Mode;
    use maki_storage::sessions::StoredWriters;
    use test_case::test_case;
    use tokio::time::advance;

    use super::*;

    const DRAFT: &str = "half a thought";
    const LONGER_DRAFT: &str = "half a thought more";
    const OF_A_PHONE: &str = "typed elsewhere";
    const MODEL_A: &str = "anthropic/model-a";
    const MODEL_B: &str = "anthropic/model-b";
    const MODEL_C: &str = "openai/model-c";
    const CAP: u32 = 50_000;
    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const THIRD: &str = "third";
    const NOT_A_DRAFT: &str = "nothing but the draft changed";

    fn start() -> SessionConfig {
        SessionConfig {
            model: MODEL_A.into(),
            mode: Mode::Build,
            thinking: None,
            thinking_picked: false,
            fast: false,
            yolo: false,
            workflow: false,
            context_window: None,
        }
    }

    fn key(name: &str) -> CommandKey {
        CommandKey(name.into())
    }

    fn fast(on: bool) -> ConfigChange {
        ConfigChange::Fast { on }
    }

    fn model(spec: &str) -> ConfigChange {
        ConfigChange::Model { model: spec.into() }
    }

    fn kept(draft: &str) -> Draft {
        Draft {
            text: draft.into(),
            writers: (!draft.is_empty()).then_some(StoredWriters::Unknown),
        }
    }

    fn started() -> Said {
        Said::starting(Draft::default())
    }

    fn drafts(said: &mut Said, draft: &str, gap: Duration) -> Vec<String> {
        let commands = said.news(kept(draft), gap).into_iter();
        let drafts = commands.map(|command| match command {
            Command::SetDraft { text, .. } => text,
            other => panic!("{NOT_A_DRAFT}: {other:?}"),
        });
        drafts.collect()
    }

    /// The first key goes out at once and the last one within the gap, however
    /// fast somebody types. A session about to be left waits for none.
    #[tokio::test(start_paused = true)]
    async fn drafts_are_paced_but_never_lost() {
        let mut said = started();
        assert!(drafts(&mut said, "", DRAFT_GAP).is_empty());
        assert_eq!(drafts(&mut said, DRAFT, DRAFT_GAP), [DRAFT]);
        assert!(drafts(&mut said, LONGER_DRAFT, DRAFT_GAP).is_empty());
        advance(DRAFT_GAP).await;
        assert_eq!(drafts(&mut said, LONGER_DRAFT, DRAFT_GAP), [LONGER_DRAFT]);
        assert_eq!(drafts(&mut said, "", Duration::ZERO), [""]);
        advance(DRAFT_GAP).await;
        assert!(drafts(&mut said, "", DRAFT_GAP).is_empty());
    }

    /// Somebody edits a pasted log. The host's log must not hold it once per key.
    #[test_case(1000, Duration::from_secs(1) ; "by_its_size")]
    #[test_case(100_000, MAX_DRAFT_GAP ; "but_within_a_few_seconds")]
    #[tokio::test(start_paused = true)]
    async fn a_large_draft_is_said_less_often(weight_ms: usize, wait: Duration) {
        let paste = LONGER_DRAFT.repeat(DRAFT_BYTES_PER_MS * weight_ms / LONGER_DRAFT.len() + 1);
        let mut said = started();
        assert_eq!(drafts(&mut said, &paste, DRAFT_GAP).len(), 1);
        advance(DRAFT_GAP).await;
        assert!(drafts(&mut said, DRAFT, DRAFT_GAP).is_empty());
        advance(wait).await;
        assert_eq!(drafts(&mut said, DRAFT, DRAFT_GAP), [DRAFT]);
        drafts(&mut said, &paste, Duration::ZERO);
        assert_eq!(drafts(&mut said, DRAFT, Duration::ZERO), [DRAFT]);
    }

    /// There is one draft for all clients, and the last one to type has it.
    #[test_case(&[DRAFT], false ; "its_own")]
    #[test_case(&[DRAFT, LONGER_DRAFT], false ; "one_that_goes_on_with_it")]
    #[test_case(&[DRAFT, OF_A_PHONE], true ; "that_of_a_phone")]
    #[test_case(&[OF_A_PHONE, DRAFT], false ; "its_own_behind_that_of_a_phone")]
    fn a_tab_knows_when_its_draft_is_gone_from_the_host(told: &[&str], is_overwritten: bool) {
        let mut said = started();
        assert_eq!(drafts(&mut said, DRAFT, Duration::ZERO), [DRAFT]);
        for text in told {
            said.heard(text);
        }
        assert_eq!(said.is_overwritten(), is_overwritten);
        assert_eq!(
            drafts(&mut said, LONGER_DRAFT, Duration::ZERO),
            [LONGER_DRAFT]
        );
        assert!(!said.is_overwritten());
    }

    /// The host has what the file has.
    #[test]
    fn a_tab_says_only_what_the_file_of_its_session_does_not() {
        let mut said = Said::starting(kept(DRAFT));
        assert_eq!(said.news(kept(DRAFT), DRAFT_GAP), None);
    }

    /// Another client's change lands while the tab's own is on its way, and
    /// the tab keeps showing both.
    #[test]
    fn a_change_elsewhere_keeps_the_tabs_pending_one() {
        let mut settings = Settings::new(start());
        settings.sent(&fast(true), &key(FIRST));

        settings.announced(SessionConfig {
            model: MODEL_C.into(),
            ..start()
        });

        assert_eq!(
            settings.shown(),
            SessionConfig {
                model: MODEL_C.into(),
                fast: true,
                ..start()
            }
        );
    }

    /// The user picks what the tab shows, while the change of another client is on its way.
    /// His pick goes out behind that one, so it stays.
    #[test]
    fn a_setting_picked_again_is_the_last_word() {
        let mut settings = Settings::new(start());
        settings.sent(&fast(false), &key(FIRST));
        settings.announced(SessionConfig {
            fast: true,
            ..start()
        });
        assert_eq!(settings.shown(), start());
    }

    /// A refusal takes back only what it refused, to what the host has now,
    /// and leaves the tab's other pending change in place.
    #[test]
    fn a_refusal_reverts_only_its_own_setting() {
        let mut settings = Settings::new(start());
        let cap = ConfigChange::ContextWindow { tokens: Some(CAP) };
        settings.sent(&model(MODEL_B), &key(FIRST));
        settings.sent(&cap, &key(SECOND));
        settings.announced(SessionConfig {
            workflow: true,
            ..start()
        });

        settings.settled(&key(FIRST));

        assert_eq!(
            settings.shown(),
            SessionConfig {
                workflow: true,
                context_window: Some(CAP),
                ..start()
            }
        );
    }

    /// The host showing the change ends it, so a later change from another
    /// client to the same setting is not overridden.
    #[test]
    fn a_shown_change_gives_way_to_a_later_one() {
        let mut settings = Settings::new(start());
        settings.sent(&fast(true), &key(FIRST));
        settings.announced(SessionConfig {
            fast: true,
            ..start()
        });
        settings.announced(start());

        assert_eq!(settings.shown(), start());
        settings.settled(&key(FIRST));
        assert_eq!(settings.shown(), start());
    }

    /// The host is two changes behind the user, and its word of the first is not that of the
    /// last one.
    #[test]
    fn a_setting_toggled_back_and_forth_stays_as_the_user_left_it() {
        let mut settings = Settings::new(start());
        let toggles = [(true, FIRST), (false, SECOND), (true, THIRD)];
        for (on, name) in toggles {
            settings.sent(&fast(on), &key(name));
        }
        for (on, name) in toggles {
            settings.announced(SessionConfig {
                fast: on,
                ..start()
            });
            assert!(settings.shown().fast, "{name}");
        }
        for (_, name) in toggles {
            settings.settled(&key(name));
            assert!(settings.shown().fast, "{name}");
        }
        assert!(!settings.is_pending());
    }

    /// A newer edit of the same setting is the pending one, so the answer to
    /// the older command leaves it alone.
    #[test]
    fn an_older_answer_leaves_a_newer_edit() {
        let mut settings = Settings::new(start());
        settings.sent(&fast(true), &key(FIRST));
        settings.sent(&fast(false), &key(SECOND));

        settings.settled(&key(FIRST));
        assert_eq!(settings.shown(), start());
        settings.announced(SessionConfig {
            fast: true,
            ..start()
        });

        assert_eq!(settings.shown(), start());
    }
}
