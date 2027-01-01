//! What waited as the last process let go of a session. Nothing sends it by itself, so the
//! next one puts it into the input box, behind the draft, for somebody to press Enter.

use std::iter;

use maki_protocol::{Draft, TEXT_GAP};
use maki_storage::sessions::{SessionMeta, StoredWriters};

const EXIT_WORD: &str = "exit";
const RUN_PREFIXES: [char; 2] = ['/', '!'];

/// Puts the queue of a session into its draft, as the box shows it once the session opens.
#[cfg(any(test, feature = "testing"))]
pub fn hold_queued_prompts(meta: &mut SessionMeta) {
    if let Some(whole) = Held::of(meta).whole() {
        store_draft(&whole, meta);
    }
    meta.queued_messages.clear();
}

/// Whether Enter in a TUI runs `text` by itself rather than send it.
pub fn runs_on_enter(text: &str) -> bool {
    let text = text.trim();
    text == EXIT_WORD || text.starts_with(RUN_PREFIXES)
}

pub(super) fn stored_draft(meta: &SessionMeta) -> Draft {
    Draft {
        text: meta.input_draft.clone().unwrap_or_default(),
        writers: meta.input_draft_writers,
    }
}

/// A box nobody wrote in is no draft.
pub(super) fn store_draft(draft: &Draft, meta: &mut SessionMeta) {
    meta.input_draft = Some(&draft.text).filter(|text| !text.is_empty()).cloned();
    meta.input_draft_writers = draft.writers;
}

#[derive(Default)]
pub(super) struct Held {
    pub(super) draft: Draft,
    /// What runs next first.
    pub(super) prompts: Vec<String>,
}

impl Held {
    pub(super) fn of(meta: &SessionMeta) -> Self {
        let queued = meta.queued_messages.iter();
        // An image sent alone has no text.
        let prompts: Vec<String> = queued
            .filter(|text| !text.trim().is_empty())
            .cloned()
            .collect();
        // A prompt is on disk ahead of the news that the box it was typed in is empty.
        let draft = stored_draft(meta);
        let is_sent = prompts.iter().any(|text| text.trim() == draft.text.trim());
        Self {
            draft: if is_sent { Draft::default() } else { draft },
            prompts,
        }
    }

    /// All of it in one box, `None` if no prompt waits. A prompt a plugin or another client
    /// sent is no command of the user, though it can read like one.
    pub(super) fn whole(&self) -> Option<Draft> {
        if self.prompts.is_empty() {
            return None;
        }
        let texts = iter::once(&self.draft.text).chain(&self.prompts);
        let runs = self.prompts.iter().any(|text| runs_on_enter(text));
        Some(Draft {
            text: texts
                .filter(|text| !text.is_empty())
                .flat_map(|text| [text.as_str(), TEXT_GAP])
                .collect(),
            writers: self
                .draft
                .writers
                .or_else(|| runs.then_some(StoredWriters::Agent)),
        })
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const DRAFT: &str = "half a thought";
    const FIRST: &str = "now the tests";
    const SECOND: &str = "and then\n\nthe docs";
    const COMMAND: &str = "/compact";
    const SHELL_LINE: &str = "!ls";

    fn stored(draft: Option<&str>, queued: &[&str]) -> SessionMeta {
        SessionMeta {
            input_draft: draft.map(str::to_owned),
            queued_messages: queued.iter().map(|text| (*text).to_owned()).collect(),
            ..SessionMeta::default()
        }
    }

    fn boxed(texts: &[&str]) -> String {
        texts.iter().flat_map(|text| [*text, TEXT_GAP]).collect()
    }

    #[test_case(Some(DRAFT), &[], DRAFT ; "a_draft_alone_stays_as_it_is")]
    #[test_case(Some(DRAFT), &[FIRST, SECOND], &boxed(&[DRAFT, FIRST, SECOND]) ; "prompts_go_behind_the_draft")]
    #[test_case(Some(FIRST), &[FIRST], &boxed(&[FIRST]) ; "a_box_from_right_before_its_enter")]
    fn a_queue_goes_into_the_box(draft: Option<&str>, queued: &[&str], expected: &str) {
        let mut meta = stored(draft, queued);
        hold_queued_prompts(&mut meta);
        assert_eq!(meta.input_draft.as_deref(), Some(expected));
        assert!(meta.queued_messages.is_empty());
    }

    #[test_case(FIRST => None ; "a_prompt")]
    #[test_case(COMMAND => Some(StoredWriters::Agent) ; "a_command")]
    #[test_case(SHELL_LINE => Some(StoredWriters::Agent) ; "a_shell_line")]
    #[test_case(EXIT_WORD => Some(StoredWriters::Agent) ; "exit")]
    fn a_restored_command_is_not_the_users(queued: &str) -> Option<StoredWriters> {
        let mut meta = stored(None, &[SECOND, queued]);
        hold_queued_prompts(&mut meta);
        meta.input_draft_writers
    }
}
