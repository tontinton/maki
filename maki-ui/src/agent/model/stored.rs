//! What must hold for a session as its host stores it, in memory and in its file.

use std::collections::HashSet;

use maki_server::testing::sessions::{Checked, check_receipts, ensure, outline};
use maki_storage::sessions::{StoredMode, StoredRule, StoredThinking};
use serde_json::to_value;

use super::world::{TITLE, Words, message_words};
use crate::AppSession;

macro_rules! same {
    ($file:expr, $had:expr, $what:expr) => {{
        let (file, had) = (&$file, &$had);
        ensure(file == had, || {
            format!("{}: stored {file:?} of {had:?}", $what)
        })?
    }};
}

fn words_in(session: &AppSession) -> Words {
    session.messages().iter().flat_map(message_words).collect()
}

/// What the user said last of a session.
#[derive(Clone)]
pub(super) struct Wanted {
    /// `None` until he names it, and its first prompt does so far.
    pub(super) title: Option<String>,
    pub(super) cwd: String,
    pub(super) mode: Option<StoredMode>,
    /// `None` until he picks one.
    pub(super) level: Option<StoredThinking>,
    pub(super) rules: Vec<StoredRule>,
}

impl Wanted {
    pub(super) fn of(session: &AppSession) -> Self {
        let meta = &session.meta;
        Self {
            title: Some(session.title.clone()).filter(|title| title.starts_with(TITLE)),
            cwd: session.cwd.clone(),
            mode: meta.mode,
            level: meta.thinking.filter(|_| meta.thinking_explicit),
            rules: meta.session_rules.clone(),
        }
    }

    /// What its host stores without asking anybody.
    pub(super) fn check_named(&self, stored: &AppSession) -> Checked {
        let kept = Self::of(stored);
        same!(kept.title, self.title, "title");
        same!(kept.cwd, self.cwd, "folder");
        same!(kept.rules, self.rules, "rules");
        Ok(())
    }

    pub(super) fn check(&self, stored: &AppSession) -> Checked {
        self.check_named(stored)?;
        let kept = Self::of(stored);
        same!(kept.mode, self.mode, "mode");
        same!(kept.level, self.level, "level");
        Ok(())
    }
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

/// Every one of `prompts` is in the transcript or in the queue, unless a plugin `refused`
/// it or a summary stands for it.
pub(super) fn check_kept(
    stored: &AppSession,
    prompts: &[String],
    refused: &HashSet<String>,
    said: &HashSet<String>,
) -> Checked {
    let is_summed_up = stored.messages().iter().any(|it| it.compaction.is_some());
    let mut words = words_in(stored);
    words.extend(stored.meta.queued_messages.iter().cloned());
    let is_kept = |text: &&String| words.contains(text) || is_summed_up && said.contains(*text);
    let mut owed = prompts.iter().filter(|text| !refused.contains(*text));
    let lost = owed.find(|text| !is_kept(text));
    ensure(lost.is_none(), || {
        format!("{lost:?} is not in the session: {words:?}")
    })
}

/// The file `stored` came out of has all of `had`, but for the times and the counters of
/// the document itself.
pub(super) fn check_file(stored: &AppSession, had: &AppSession) -> Checked {
    ensure(stored.messages() == had.messages(), || {
        let (stored, had) = (outline(stored.messages()), outline(had.messages()));
        format!("messages: stored {stored:?} of {had:?}")
    })?;
    same!(stored.version, had.version, "version");
    same!(stored.frame(), had.frame(), "frame");
    same!(stored.title, had.title, "title");
    same!(stored.cwd, had.cwd, "folder");
    same!(stored.model, had.model, "model");
    same!(stored.meta, had.meta, "meta");
    same!(stored.token_usage, had.token_usage, "bill");
    same!(
        stored.usage_by_spec(),
        had.usage_by_spec(),
        "spend by model"
    );
    same!(stored.subagents(), had.subagents(), "tasks");
    same!(
        to_value(stored.subagent_messages()).ok(),
        to_value(had.subagent_messages()).ok(),
        "transcripts of tasks"
    );
    same!(
        to_value(stored.tool_outputs()).ok(),
        to_value(had.tool_outputs()).ok(),
        "outputs"
    );
    Ok(())
}

/// The file is as the session was opened from it, so all `had` has beyond that is what the
/// open repaired or settled, and nothing the user set or said.
pub(super) fn check_opened(stored: &AppSession, had: &AppSession) -> Checked {
    same!(words_in(stored), words_in(had), "said");
    same!(stored.meta.input_draft, had.meta.input_draft, "draft");
    same!(
        stored.meta.queued_messages,
        had.meta.queued_messages,
        "queue"
    );
    Wanted::of(had).check(stored)
}
