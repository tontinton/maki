//! What must hold for a session as its host stores it, and for what the user set in it.

use std::collections::HashSet;

use maki_protocol::{Mode, RuleLayer, SessionView};
use maki_server::persist::hold_queued_prompts;
use maki_server::testing::sessions::{Checked, check_receipts, ensure};
use maki_storage::sessions::{SessionMeta, StoredMode, StoredRule, StoredThinking};

use super::desk::{Words, message_words, words_of};
use crate::AppSession;

pub(super) const TITLE: &str = "title-";

macro_rules! same {
    ($kept:expr, $wanted:expr, $what:expr) => {{
        let (kept, wanted) = (&$kept, &$wanted);
        ensure(kept == wanted, || {
            format!("{}: {kept:?}, and the user wants {wanted:?}", $what)
        })?
    }};
}

pub(super) fn words_in(session: &AppSession) -> Words {
    session.messages().iter().flat_map(message_words).collect()
}

/// The input box `meta` stands for, with the first `held` of the prompts behind its draft.
pub(super) fn boxed(meta: &SessionMeta, held: usize) -> String {
    let mut meta = meta.clone();
    meta.queued_messages.truncate(held);
    hold_queued_prompts(&mut meta);
    meta.input_draft.unwrap_or_default()
}

/// What the user said last of a session.
#[derive(Clone, Debug)]
pub(super) struct Wanted {
    /// `None` until he names it, and its first prompt does so far.
    pub(super) title: Option<String>,
    pub(super) cwd: String,
    pub(super) mode: StoredMode,
    /// `None` until he picks one.
    pub(super) level: Option<StoredThinking>,
    pub(super) yolo: bool,
    pub(super) rules: Vec<StoredRule>,
}

impl Wanted {
    pub(super) fn new(cwd: &str) -> Self {
        Self {
            title: None,
            cwd: cwd.to_owned(),
            mode: StoredMode::Build,
            level: None,
            yolo: false,
            rules: Vec::new(),
        }
    }

    pub(super) fn of(session: &AppSession) -> Self {
        let meta = &session.meta;
        Self {
            title: named(&session.title),
            cwd: session.cwd.clone(),
            mode: meta.mode.unwrap_or(StoredMode::Build),
            level: meta.thinking.filter(|_| meta.thinking_explicit),
            yolo: meta.yolo.unwrap_or_default(),
            rules: meta.session_rules.clone(),
        }
    }

    /// What of it goes along with `/new` and with a tab that has no message.
    pub(super) fn without_a_file(&self) -> Self {
        Self {
            title: None,
            rules: Vec::new(),
            ..self.clone()
        }
    }

    pub(super) fn check(&self, stored: &AppSession) -> Checked {
        self.check_that(Self::of(stored))
    }

    /// The fold of a client, which has no folder until the session moved.
    pub(super) fn check_told(&self, view: &SessionView) -> Checked {
        let Some(config) = &view.config else {
            return Err("the session has no settings".into());
        };
        let level = config
            .thinking
            .as_deref()
            .filter(|_| config.thinking_picked);
        let rules = view.permission_rules.iter().flat_map(|told| &told.rules);
        let rules = rules.filter(|rule| rule.layer == RuleLayer::Session);
        let wanted = self.rules.iter().map(|rule| &rule.tool);
        same!(
            rules.map(|rule| &rule.tool).collect::<HashSet<_>>(),
            wanted.collect::<HashSet<_>>(),
            "the rules on screen"
        );
        self.check_that(Self {
            title: view.title.as_deref().and_then(named),
            cwd: match &view.cwd {
                Some(cwd) => cwd.to_string_lossy().into_owned(),
                None => self.cwd.clone(),
            },
            mode: match config.mode {
                Mode::Build => StoredMode::Build,
                Mode::Plan { .. } => StoredMode::Plan,
            },
            level: level.and_then(|level| StoredThinking::parse_setting(level).ok()),
            yolo: config.yolo,
            rules: self.rules.clone(),
        })
    }

    fn check_that(&self, kept: Self) -> Checked {
        same!(kept.title, self.title, "title");
        same!(kept.cwd, self.cwd, "folder");
        same!(kept.rules, self.rules, "rules");
        same!(kept.mode, self.mode, "mode");
        same!(kept.level, self.level, "level");
        same!(kept.yolo, self.yolo, "yolo");
        Ok(())
    }

    /// Each setting is one of `all`, what the user wanted since the host was last at rest. One
    /// that hangs took some of them.
    pub(super) fn check_any(all: &[Self], stored: &AppSession) -> Checked {
        let kept = Self::of(stored);
        let has = |is_it: &dyn Fn(&Self) -> bool| all.iter().any(is_it);
        let is_known = has(&|it| it.title == kept.title)
            && has(&|it| it.cwd == kept.cwd)
            && has(&|it| it.rules == kept.rules)
            && has(&|it| it.mode == kept.mode)
            && has(&|it| it.level == kept.level)
            && has(&|it| it.yolo == kept.yolo);
        ensure(is_known, || {
            format!("the session has {kept:?}, and the user wanted {all:?}")
        })
    }
}

fn named(title: &str) -> Option<String> {
    title.starts_with(TITLE).then(|| title.to_owned())
}

/// Every receipt is answered or owed, nothing shows or waits twice, no prompt waits that
/// ran, and the bill is what its models spent.
pub(super) fn check_alone(stored: &AppSession) -> Checked {
    check_receipts(stored)?;
    let said = words_in(stored);
    let queued = &stored.meta.queued_messages;
    let mut seen = HashSet::new();
    let twice = said.iter().chain(queued).find(|word| !seen.insert(*word));
    ensure(twice.is_none(), || {
        format!("{twice:?} is there twice: said {said:?}, queued {queued:?}")
    })?;
    let billed = stored.token_usage;
    let rows = stored.usage_by_spec().values();
    let rows = rows.fold((0, 0), |(input, output), row| {
        (input + row.input, output + row.output)
    });
    ensure(rows == (billed.input, billed.output), || {
        format!("billed {billed:?} for a spend of {rows:?}")
    })
}

/// Every one of `prompts` is in the transcript, in the queue or in the input box, unless a
/// plugin `refused` it or a summary stands for it.
pub(super) fn check_kept(
    stored: &AppSession,
    prompts: &[String],
    refused: &HashSet<String>,
    said: &HashSet<String>,
) -> Checked {
    let is_summed_up = stored.messages().iter().any(|it| it.compaction.is_some());
    let mut words = words_in(stored);
    words.extend(stored.meta.queued_messages.iter().cloned());
    words.extend(words_of(
        stored.meta.input_draft.as_deref().unwrap_or_default(),
    ));
    let is_kept = |text: &&String| words.contains(text) || is_summed_up && said.contains(*text);
    let mut owed = prompts.iter().filter(|text| !refused.contains(*text));
    let lost = owed.find(|text| !is_kept(text));
    ensure(lost.is_none(), || {
        format!("{lost:?} is not in the session: {words:?}")
    })
}
