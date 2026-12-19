//! The tab's view of its session's settings. The host has the truth: the
//! tab shows the host's settings with its own changes laid over them, each
//! until the host shows it or refuses it. So two clients editing at once
//! never undo each other, and a refusal takes back only what it refused.

use std::mem;

use maki_protocol::{CommandKey, ConfigChange, SessionConfig};

/// A change the tab sent that the host has not shown yet.
struct Pending {
    change: ConfigChange,
    key: CommandKey,
}

pub(super) struct Settings {
    /// What the host announced last.
    host: SessionConfig,
    /// What the tab showed when it last sent or adopted, so only its own
    /// edits go out.
    told: SessionConfig,
    /// The latest change of each setting.
    pending: Vec<Pending>,
}

impl Settings {
    pub(super) fn new(config: SessionConfig) -> Self {
        Self {
            host: config.clone(),
            told: config,
            pending: Vec::new(),
        }
    }

    /// The changes from what the tab was told to `wanted`, each under the
    /// key `mint` gives its command, model first.
    pub(super) fn edits(
        &mut self,
        wanted: SessionConfig,
        mut mint: impl FnMut() -> CommandKey,
    ) -> Vec<(CommandKey, ConfigChange)> {
        let changes = config_changes(&self.told, &wanted);
        self.told = wanted;
        changes
            .into_iter()
            .map(|change| {
                let key = mint();
                self.pending
                    .retain(|pending| !same_setting(&pending.change, &change));
                self.pending.push(Pending {
                    change: change.clone(),
                    key: key.clone(),
                });
                (key, change)
            })
            .collect()
    }

    /// The host's settings, whoever changed them. A change they show is no
    /// longer pending.
    pub(super) fn announced(&mut self, config: SessionConfig) {
        self.pending
            .retain(|pending| !shows(&config, &pending.change));
        self.host = config;
    }

    /// The host answered the command `key`. Its change is no longer pending
    /// either way: the host announces what a command changed before it
    /// answers, so an accepted one is in `host` already. `false` when it was
    /// not pending any more.
    pub(super) fn settled(&mut self, key: &CommandKey) -> bool {
        let before = self.pending.len();
        self.pending.retain(|pending| pending.key != *key);
        self.pending.len() != before
    }

    /// What the tab shows: the host's settings under its pending changes.
    pub(super) fn shown(&self) -> SessionConfig {
        let mut shown = self.host.clone();
        for pending in &self.pending {
            apply(&mut shown, &pending.change);
        }
        shown
    }

    /// The tab adopted `config`, which then need not go back.
    pub(super) fn adopted(&mut self, config: SessionConfig) {
        self.told = config;
    }
}

/// What it takes to move the host from `old` to `new`. The model goes
/// first, since thinking and fast are read against it.
fn config_changes(old: &SessionConfig, new: &SessionConfig) -> Vec<ConfigChange> {
    let mut changes = Vec::new();
    if old.model != new.model {
        changes.push(ConfigChange::Model {
            model: new.model.clone(),
        });
    }
    if old.mode != new.mode {
        changes.push(ConfigChange::Mode {
            mode: new.mode.clone(),
        });
    }
    if old.thinking != new.thinking {
        changes.push(ConfigChange::Thinking {
            thinking: new.thinking.clone(),
        });
    }
    if old.fast != new.fast {
        changes.push(ConfigChange::Fast { on: new.fast });
    }
    if old.yolo != new.yolo {
        changes.push(ConfigChange::Yolo { on: new.yolo });
    }
    if old.workflow != new.workflow {
        changes.push(ConfigChange::Workflow { on: new.workflow });
    }
    if old.context_window != new.context_window {
        changes.push(ConfigChange::ContextWindow {
            tokens: new.context_window,
        });
    }
    changes
}

fn same_setting(one: &ConfigChange, other: &ConfigChange) -> bool {
    mem::discriminant(one) == mem::discriminant(other)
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
        ConfigChange::Unknown(_) => true,
    }
}

fn apply(config: &mut SessionConfig, change: &ConfigChange) {
    match change {
        ConfigChange::Model { model } => config.model.clone_from(model),
        ConfigChange::Mode { mode } => config.mode = mode.clone(),
        ConfigChange::Thinking { thinking } => config.thinking.clone_from(thinking),
        ConfigChange::Fast { on } => config.fast = *on,
        ConfigChange::Yolo { on } => config.yolo = *on,
        ConfigChange::Workflow { on } => config.workflow = *on,
        ConfigChange::ContextWindow { tokens } => config.context_window = *tokens,
        ConfigChange::Unknown(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::Mode;

    use super::*;

    const MODEL_A: &str = "anthropic/model-a";
    const MODEL_B: &str = "anthropic/model-b";
    const MODEL_C: &str = "openai/model-c";
    const CAP: u32 = 50_000;
    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const OUT_OF_KEYS: &str = "a case sends two changes at most";

    fn start() -> SessionConfig {
        SessionConfig {
            model: MODEL_A.into(),
            mode: Mode::Build,
            thinking: None,
            fast: false,
            yolo: false,
            workflow: false,
            context_window: None,
        }
    }

    fn keys() -> impl FnMut() -> CommandKey {
        let mut minted = [FIRST, SECOND].into_iter();
        move || CommandKey(minted.next().expect(OUT_OF_KEYS).into())
    }

    fn key(name: &str) -> CommandKey {
        CommandKey(name.into())
    }

    /// Only what changed goes to the host, the model ahead of the rest.
    #[test]
    fn a_pass_sends_only_what_changed() {
        let mut settings = Settings::new(start());
        assert!(settings.edits(start(), keys()).is_empty());
        let wanted = SessionConfig {
            fast: true,
            model: MODEL_B.into(),
            ..start()
        };
        assert_eq!(
            settings.edits(wanted, keys()),
            [
                (
                    key(FIRST),
                    ConfigChange::Model {
                        model: MODEL_B.into()
                    }
                ),
                (key(SECOND), ConfigChange::Fast { on: true }),
            ]
        );
    }

    /// Another client's change lands while the tab's own is on its way, and
    /// the tab keeps showing both.
    #[test]
    fn a_change_elsewhere_keeps_the_tabs_pending_one() {
        let mut settings = Settings::new(start());
        let edits = settings.edits(
            SessionConfig {
                fast: true,
                ..start()
            },
            keys(),
        );
        assert_eq!(edits.len(), 1);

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

    /// A refusal takes back only what it refused, to what the host has now,
    /// and leaves the tab's other pending change in place.
    #[test]
    fn a_refusal_reverts_only_its_own_setting() {
        let mut settings = Settings::new(start());
        settings.edits(
            SessionConfig {
                model: MODEL_B.into(),
                context_window: Some(CAP),
                ..start()
            },
            keys(),
        );
        settings.announced(SessionConfig {
            workflow: true,
            ..start()
        });

        assert!(settings.settled(&key(FIRST)));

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
        settings.edits(
            SessionConfig {
                fast: true,
                ..start()
            },
            keys(),
        );
        settings.announced(SessionConfig {
            fast: true,
            ..start()
        });
        settings.announced(start());

        assert_eq!(settings.shown(), start());
        assert!(!settings.settled(&key(FIRST)));
    }

    /// A newer edit of the same setting is the pending one, so the answer to
    /// the older command leaves it alone.
    #[test]
    fn an_older_answer_leaves_a_newer_edit() {
        let mut settings = Settings::new(start());
        let mut minted = keys();
        settings.edits(
            SessionConfig {
                fast: true,
                ..start()
            },
            &mut minted,
        );
        settings.edits(start(), &mut minted);

        assert!(!settings.settled(&key(FIRST)));
        settings.announced(SessionConfig {
            fast: true,
            ..start()
        });

        assert_eq!(settings.shown(), start());
    }
}
