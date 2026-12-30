//! The tab's view of its session's settings. The host has the truth: the
//! tab shows the host's settings with its own changes laid over them, each
//! until the host shows it or refuses it. So two clients editing at once
//! never undo each other, and a refusal takes back only what it refused.
//!
//! What else the session keeps ([`Kept`]) the tab only says, and only when it
//! changed in the tab itself. It never answers what another client set, or two
//! tabs on one session would answer each other for good.

use std::mem;
use std::path::Path;
use std::time::Duration;

use maki_protocol::{Command, CommandKey, ConfigChange, DraftWriters, PlanFile, SessionConfig};
use maki_server::persist::{Asked, Draft};
use maki_storage::sessions::{SessionMeta, StoredWriters};
use tokio::time::Instant;

/// The shortest gap between two drafts, so a fast typist costs a few events a
/// second and not one per key.
pub(crate) const DRAFT_GAP: Duration = Duration::from_millis(200);
/// Each draft goes into the host's log as a whole, so a large one waits longer for the
/// next, or a few would push out all else.
const DRAFT_BYTES_PER_MS: usize = 128;
/// A crash takes no more of a draft than this, however large it is.
const MAX_DRAFT_GAP: Duration = Duration::from_secs(3);

/// What the session file keeps that is no setting, as the tab has it.
pub(crate) struct Kept {
    pub(crate) draft: Draft,
    pub(crate) plan: Option<PlanFile>,
    pub(crate) asked: Asked,
}

/// What of [`Kept`] the tab said last.
pub(crate) struct Said {
    draft: Draft,
    plan: Option<PlanFile>,
    asked: Asked,
    drafted_at: Option<Instant>,
    /// The host has yet to say that it knows `plan`.
    is_plan_unheard: bool,
    holds_wakes: bool,
}

impl Said {
    /// The host goes on from what the session has, and was told `asked` as it took it.
    pub(super) fn starting(meta: &SessionMeta, asked: Asked) -> Self {
        Self {
            draft: Draft {
                text: meta.input_draft.clone().unwrap_or_default(),
                writers: meta.input_draft_writers,
            },
            plan: meta.plan_path.as_ref().map(|path| PlanFile {
                path: path.into(),
                shown: meta.plan_written,
                content: None,
            }),
            asked,
            drafted_at: None,
            is_plan_unheard: false,
            holds_wakes: false,
        }
    }

    /// To a host that holds wakes until the tab says that it need not, see
    /// [`AttachingHost::attach`](maki_server::AttachingHost::attach).
    pub(super) fn holding_wakes(self) -> Self {
        Self {
            holds_wakes: true,
            ..self
        }
    }

    /// What changed in the tab since it last said it. A draft waits until the last
    /// one is `draft_gap` old, or longer after a large one. Without a gap it goes at
    /// once.
    pub(super) fn news(
        &mut self,
        kept: Kept,
        draft_gap: Duration,
    ) -> (Option<Asked>, Vec<Command>) {
        let Kept { draft, plan, asked } = kept;
        let mut commands = Vec::new();
        if self.plan != plan {
            commands.push(Command::SetPlanFile {
                path: plan.as_ref().map(|plan| plan.path.clone()),
                shown: plan.as_ref().is_some_and(|plan| plan.shown),
            });
            self.plan = plan;
            self.is_plan_unheard = true;
        }
        let weight = Duration::from_millis((self.draft.text.len() / DRAFT_BYTES_PER_MS) as u64);
        let may_go = |at: Instant| {
            draft_gap.is_zero() || at.elapsed() >= draft_gap.max(weight.min(MAX_DRAFT_GAP))
        };
        if self.draft != draft && self.drafted_at.is_none_or(may_go) {
            commands.push(Command::SetDraft {
                text: draft.text.clone(),
                writers: draft.writers.map(|writers| match writers {
                    StoredWriters::Agent => DraftWriters::Agent,
                    StoredWriters::Unknown => DraftWriters::Unvouched,
                }),
            });
            self.draft = draft;
            self.drafted_at = Some(Instant::now());
        }
        let is_news = self.asked != asked;
        self.asked = asked;
        (is_news.then_some(asked), commands)
    }

    /// Whether that is news to the host.
    pub(super) fn holds_wakes(&mut self, on: bool) -> bool {
        mem::replace(&mut self.holds_wakes, on) != on
    }

    pub(super) fn is_holding_wakes(&self) -> bool {
        self.holds_wakes
    }

    /// The host said that its plan file is `path`. A change of the mode says one too, which
    /// can be ahead of what the tab said behind it.
    pub(super) fn heard_plan(&mut self, path: Option<&Path>, shown: bool) {
        let plan = self.plan.as_ref();
        let is_same = plan.map(|plan| plan.path.as_path()) == path
            && plan.is_some_and(|plan| plan.shown) == shown;
        self.is_plan_unheard &= !is_same;
    }

    /// See [`Leaving::plan`](maki_server::persist::Leaving::plan).
    pub(super) fn unheard_plan(&self) -> Option<Option<PlanFile>> {
        self.is_plan_unheard.then(|| self.plan.clone())
    }

    /// The tab took `plan` over from the host's plan mode, so it need not go back.
    /// The text comes from the host alone, and must not make it look like news.
    pub(super) fn adopted_plan(&mut self, plan: Option<PlanFile>) {
        let plan = plan.map(|plan| PlanFile {
            content: None,
            ..plan
        });
        self.is_plan_unheard &= self.plan == plan;
        self.plan = plan;
    }
}

/// A change the tab sent that the host has yet to answer.
struct Pending {
    change: ConfigChange,
    key: CommandKey,
    /// What the host announced has it, or looks like it. That can be older than the change,
    /// so only the answer tells what the host got to.
    is_shown: bool,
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
                self.sent(&change, &key);
                (key, change)
            })
            .collect()
    }

    /// Whether the user set again what the tab said last, which [`Self::edits`] does not
    /// find. It goes out under `key` all the same: another client can have changed it
    /// since, and the tab has yet to hear of that.
    pub(super) fn repeats(&mut self, change: &ConfigChange, key: &CommandKey) -> bool {
        let is_told = shows(&self.told, change);
        if is_told {
            self.sent(change, key);
        }
        is_told
    }

    fn sent(&mut self, change: &ConfigChange, key: &CommandKey) {
        self.pending
            .retain(|pending| !same_setting(&pending.change, change));
        self.pending.push(Pending {
            change: change.clone(),
            key: key.clone(),
            is_shown: false,
        });
    }

    /// The host's settings, whoever changed them.
    pub(super) fn announced(&mut self, config: SessionConfig) {
        for pending in &mut self.pending {
            pending.is_shown |= shows(&config, &pending.change);
        }
        self.host = config;
    }

    /// The host answered the command `key`. Its change is no longer pending
    /// either way: the host announces what a command changed before it
    /// answers, so an accepted one is in `host` already. `false` when the host
    /// showed it before, or the tab changed the setting again.
    pub(super) fn settled(&mut self, key: &CommandKey) -> bool {
        let settled = self.pending.extract_if(.., |pending| pending.key == *key);
        settled.fold(false, |moves, pending| moves | !pending.is_shown)
    }

    /// The changes the host has yet to answer.
    pub(super) fn unheard(&self) -> Vec<ConfigChange> {
        let pending = self.pending.iter();
        pending.map(|pending| pending.change.clone()).collect()
    }

    /// What the tab shows: the host's settings under its pending changes.
    pub(super) fn shown(&self) -> SessionConfig {
        let mut shown = self.host.clone();
        for pending in self.pending.iter().filter(|pending| !pending.is_shown) {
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
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::Mode;
    use maki_storage::sessions::StoredThinking;
    use test_case::test_case;
    use tokio::time::advance;

    use super::*;

    const PLAN: &str = "plan.md";
    const DRAFT: &str = "half a thought";
    const LONGER_DRAFT: &str = "half a thought more";
    const MODEL_A: &str = "anthropic/model-a";
    const MODEL_B: &str = "anthropic/model-b";
    const MODEL_C: &str = "openai/model-c";
    const CAP: u32 = 50_000;
    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const NOT_A_DRAFT: &str = "nothing but the draft changed";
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

    const ASKED: Asked = Asked {
        thinking: StoredThinking::Adaptive,
        thinking_explicit: true,
        fast: false,
    };

    fn kept(draft: &str) -> Kept {
        Kept {
            draft: Draft {
                text: draft.into(),
                writers: (!draft.is_empty()).then_some(StoredWriters::Unknown),
            },
            plan: None,
            asked: ASKED,
        }
    }

    fn started() -> Said {
        Said::starting(&SessionMeta::default(), ASKED)
    }

    fn drafts(said: &mut Said, draft: &str, gap: Duration) -> Vec<String> {
        let (_, commands) = said.news(kept(draft), gap);
        let drafts = commands.into_iter().map(|command| match command {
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

    /// An idle tab says nothing, and a plan mode the host named is no news to it.
    #[test]
    fn what_the_tab_keeps_is_said_once() {
        let mut said = started();
        let plan = |shown| {
            Some(PlanFile {
                path: PLAN.into(),
                shown,
                content: None,
            })
        };
        let planned = |shown| Kept {
            plan: plan(shown),
            ..kept("")
        };
        said.adopted_plan(plan(false).map(|plan| PlanFile {
            content: Some(PLAN.into()),
            ..plan
        }));
        let asked = Asked {
            fast: true,
            ..ASKED
        };
        let faster = Kept {
            asked,
            ..planned(false)
        };
        assert_eq!(said.news(planned(false), DRAFT_GAP), (None, Vec::new()));
        assert_eq!(said.news(faster, DRAFT_GAP), (Some(asked), Vec::new()));
        said.asked = ASKED;
        let shown = Command::SetPlanFile {
            path: Some(PLAN.into()),
            shown: true,
        };
        assert_eq!(said.news(planned(true), DRAFT_GAP), (None, vec![shown]));
        assert_eq!(said.news(planned(true), DRAFT_GAP), (None, Vec::new()));
    }

    /// The host has what the file has, and not what became of it since: a plan file can
    /// be gone.
    #[test]
    fn a_tab_says_only_what_the_file_of_its_session_does_not() {
        let meta = SessionMeta {
            input_draft: Some(DRAFT.into()),
            input_draft_writers: Some(StoredWriters::Unknown),
            plan_path: Some(PLAN.into()),
            plan_written: true,
            ..SessionMeta::default()
        };
        let mut said = Said::starting(&meta, ASKED);
        let gone = Command::SetPlanFile {
            path: None,
            shown: false,
        };
        assert_eq!(said.news(kept(DRAFT), DRAFT_GAP), (None, vec![gone]));
    }

    /// A tab that leaves says what its host may not have got to, and nothing it heard of,
    /// or it would undo what another client set since.
    #[test]
    fn a_plan_is_unheard_until_the_host_says_it() {
        let mut said = started();
        assert_eq!(said.unheard_plan(), None);
        let plan = || PlanFile {
            path: PLAN.into(),
            shown: true,
            content: None,
        };
        let kept = Kept {
            plan: Some(plan()),
            ..kept("")
        };
        said.news(kept, DRAFT_GAP);
        said.heard_plan(Some(PLAN.as_ref()), false);
        said.adopted_plan(Some(plan()));
        assert_eq!(said.unheard_plan(), Some(Some(plan())));
        said.heard_plan(Some(PLAN.as_ref()), true);
        assert_eq!(said.unheard_plan(), None);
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

    /// The user picks what the tab shows, while the change of another client is on its way.
    /// His pick goes out behind that one, so it stays.
    #[test]
    fn a_setting_picked_again_is_the_last_word() {
        let mut settings = Settings::new(start());
        let slow = ConfigChange::Fast { on: false };
        assert!(settings.repeats(&slow, &key(FIRST)));
        settings.announced(SessionConfig {
            fast: true,
            ..start()
        });
        assert_eq!(settings.shown(), start());
        assert_eq!(settings.unheard(), [slow]);
        assert!(settings.edits(start(), keys()).is_empty());
    }

    /// Or it would go out twice.
    #[test]
    fn a_new_pick_is_left_to_the_edits() {
        let mut settings = Settings::new(start());
        assert!(!settings.repeats(&ConfigChange::Fast { on: true }, &key(FIRST)));
        assert_eq!(settings.unheard(), []);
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

    /// The user changes his mind twice while the host is behind. That it starts out as the
    /// last wish says is no answer.
    #[test]
    fn an_older_announcement_answers_no_change() {
        let mut settings = Settings::new(start());
        let fast = SessionConfig {
            fast: true,
            ..start()
        };
        settings.edits(fast, || key(FIRST));
        settings.edits(start(), || key(SECOND));
        settings.announced(start());
        settings.settled(&key(FIRST));
        assert_eq!(settings.unheard(), [ConfigChange::Fast { on: false }]);
        settings.settled(&key(SECOND));
        assert_eq!(settings.unheard(), []);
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
