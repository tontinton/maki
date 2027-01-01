//! One tool call id names one call of a session, its subagents included. Some
//! providers number their calls from zero on every turn, so a repeated id is
//! replaced as the reply enters the agent, before any event, dispatch or
//! history sees it.

use std::collections::HashSet;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_providers::{ContentBlock, Message};
use tracing::debug;

use crate::session::StoredSession;

/// OpenAI's chat API takes no longer id.
const MAX_ID_LEN: usize = 40;
/// Stands in for an empty id that repeats.
const EMPTY_ID_STEM: &str = "call";

/// Every id the session has used. A clone is the same set, so a subagent gets
/// one: its outputs are stored in one map with those of its session. The set
/// only grows, because a call that a compaction or a rewind took out of the
/// history can still run in the background or have a row on screen.
#[derive(Clone, Default)]
pub struct CallIds(Arc<Mutex<HashSet<String>>>);

impl CallIds {
    /// The ids `session` keeps state under. They can outlive their call in
    /// the messages, which the history claims itself.
    pub fn stored(session: &StoredSession) -> Self {
        let ids = Self::default();
        for messages in session.subagent_messages().values() {
            ids.claim(messages);
        }
        ids.lock().extend(
            session
                .tool_outputs()
                .keys()
                .chain(session.subagent_messages().keys())
                .chain(session.subagents().iter().map(|task| &task.tool_use_id))
                .chain(&session.meta.pending_background)
                .chain(&session.meta.forgotten_tasks)
                .cloned(),
        );
        ids
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.lock().contains(id)
    }

    pub(super) fn claim(&self, messages: &[Message]) {
        let mut used = self.lock();
        for message in messages {
            for (id, ..) in message.tool_uses() {
                if !used.contains(id) {
                    used.insert(id.to_owned());
                }
            }
        }
    }

    pub(super) fn reply(&self) -> ReplyIds {
        ReplyIds {
            used: self.clone(),
            announced: Vec::new(),
            held: Vec::new(),
        }
    }

    /// `raw` itself unless it is used, then an id made from it.
    pub(super) fn take(&self, raw: &str) -> String {
        let mut used = self.lock();
        let id = if used.contains(raw) {
            let id = fresh_id(raw, &used);
            debug!(raw, id, "the provider repeated a tool call id");
            id
        } else {
            raw.to_owned()
        };
        used.insert(id.clone());
        id
    }

    fn lock(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Counts from the number of used ids, so a long session finds a free one at
/// once instead of walking past every id it made before.
///
/// Kimi's `functions.bash:0` keeps its shape and is never cut. The model copies
/// the ids it sees, and a server reads the tool's name out of them.
fn fresh_id(raw: &str, used: &HashSet<String>) -> String {
    let numbered = raw
        .rsplit_once(':')
        .filter(|(_, number)| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()));
    let stem = if raw.is_empty() { EMPTY_ID_STEM } else { raw };
    let mut number = used.len();
    loop {
        let id: String = match numbered {
            Some((name, _)) => format!("{name}:{number}"),
            None => {
                let suffix = format!("_{number}");
                stem.chars()
                    .take(MAX_ID_LEN - suffix.len())
                    .chain(suffix.chars())
                    .collect()
            }
        };
        if !used.contains(&id) {
            return id;
        }
        number += 1;
    }
}

/// What the provider sent and what the call was announced as, in order.
type Announced = Vec<(String, String)>;

/// Calls that share a raw id come apart by their order.
fn take_first(announced: &mut Announced, raw: &str) -> Option<String> {
    let at = announced.iter().position(|(sent, _)| sent == raw)?;
    Some(announced.remove(at).1)
}

/// The ids of one reply, over all attempts at it.
pub(super) struct ReplyIds {
    used: CallIds,
    announced: Announced,
    /// From failed attempts, for the next one to announce again. They stay
    /// used meanwhile, or a subagent running beside could take one.
    held: Announced,
}

impl ReplyIds {
    fn take(&mut self, raw: &str) -> String {
        take_first(&mut self.held, raw).unwrap_or_else(|| self.used.take(raw))
    }

    /// For a call that starts to stream.
    pub(super) fn announce(&mut self, raw: String) -> String {
        let id = self.take(&raw);
        self.announced.push((raw, id.clone()));
        id
    }

    /// Gives the calls of the finished reply the ids they were announced as.
    /// One that never streamed gets its id now. What only a failed attempt
    /// announced never ran, so it is free again.
    pub(super) fn settle(mut self, message: &mut Message) {
        for block in Arc::make_mut(&mut message.content) {
            let ContentBlock::ToolUse { id, .. } = block else {
                continue;
            };
            *id = match take_first(&mut self.announced, id) {
                Some(announced) => announced,
                None => self.take(id),
            };
        }
        if self.held.is_empty() {
            return;
        }
        let mut used = self.used.lock();
        for (_, id) in &self.held {
            used.remove(id);
        }
    }

    /// The attempt is void, so the next one gets its ids, first ones first.
    pub(super) fn retract(&mut self) {
        self.announced.append(&mut self.held);
        mem::swap(&mut self.announced, &mut self.held);
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use maki_providers::Role;
    use serde_json::json;
    use test_case::test_case;

    use super::*;

    const RAW: &str = "call_0";
    const OTHER: &str = "call_1";
    const TOOL: &str = "bash";
    const LONG: &str = "chatcmpl-tool-0123456789abcdef0123456789abcdef";
    const KIMI: &str = "functions.bash:0";
    const LONG_KIMI: &str = "functions.github__create_pull_request_review:0";
    const PARALLEL: usize = 8;
    const ONE_ID_EACH: &str = "conversations of one session must never share an id";
    const HELD: &str = "an id must stay used until the retry had its chance to take it";

    fn reply_of(ids: &[&str]) -> Message {
        Message {
            role: Role::Assistant,
            content: ids
                .iter()
                .map(|id| ContentBlock::tool_use(*id, TOOL, json!({})))
                .collect::<Vec<_>>()
                .into(),
            ..Default::default()
        }
    }

    fn ids_of(message: &Message) -> Vec<&str> {
        message.tool_uses().map(|(id, ..)| id).collect()
    }

    fn used(ids: &[&str]) -> CallIds {
        let used = CallIds::default();
        used.claim(&[reply_of(ids)]);
        used
    }

    #[test_case(RAW, "call_0_1" ; "a_valid_id_is_the_prefix")]
    #[test_case(KIMI, "functions.bash:1" ; "a_kimi_id_gets_another_number")]
    #[test_case(LONG_KIMI, "functions.github__create_pull_request_review:1" ; "a_long_kimi_id_keeps_its_name")]
    #[test_case("bash:x0", "bash:x0_1" ; "a_colon_without_a_number_is_no_kimi_id")]
    #[test_case("bash:", "bash:_1" ; "a_colon_at_the_end_is_no_kimi_id")]
    #[test_case("héé", "héé_1" ; "every_character_stays")]
    #[test_case(LONG, "chatcmpl-tool-0123456789abcdef01234567_1" ; "a_long_id_is_cut")]
    #[test_case("", "call_1" ; "an_empty_id_gets_a_name")]
    fn a_repeated_id_gets_a_new_one_of_its_shape(raw: &str, expected: &str) {
        assert_eq!(used(&[raw]).take(raw), expected);
    }

    #[test_case(RAW ; "short")]
    #[test_case(KIMI ; "kimi")]
    #[test_case(LONG ; "too_long")]
    #[test_case("" ; "empty")]
    fn an_id_not_used_yet_stays_as_it_is(raw: &str) {
        assert_eq!(used(&[OTHER]).take(raw), raw);
    }

    #[test]
    fn a_new_id_never_lands_on_a_used_one() {
        let used = used(&[RAW, "call_0_2"]);

        assert_eq!(used.take(RAW), "call_0_3");
    }

    #[test_case(&[RAW, RAW], &[RAW, RAW] ; "both_streamed")]
    #[test_case(&[RAW], &[RAW, RAW] ; "the_second_never_streamed")]
    #[test_case(&[], &[RAW, RAW] ; "none_streamed")]
    #[test_case(&[OTHER, RAW, RAW], &[RAW, OTHER, RAW] ; "another_call_between")]
    fn a_reply_settles_on_the_ids_it_announced(streamed: &[&str], sent: &[&str]) {
        let mut ids = used(&[RAW]).reply();
        let announced: Vec<String> = streamed
            .iter()
            .map(|raw| ids.announce((*raw).to_owned()))
            .collect();
        let mut message = reply_of(sent);

        ids.settle(&mut message);

        let settled = ids_of(&message);
        assert!(announced.iter().all(|id| settled.contains(&id.as_str())));
        assert!(!settled.contains(&RAW));
        assert_eq!(settled.iter().collect::<HashSet<_>>().len(), sent.len());
    }

    #[test]
    fn calls_that_share_an_id_settle_in_order() {
        let mut ids = CallIds::default().reply();
        let announced = [ids.announce(RAW.into()), ids.announce(RAW.into())];
        let mut message = reply_of(&[RAW, RAW]);

        ids.settle(&mut message);

        assert_eq!(ids_of(&message), announced);
    }

    /// A cancel mid-stream leaves the row of the call behind.
    #[test]
    fn a_cut_reply_keeps_its_ids_used() {
        let used = CallIds::default();
        used.reply().announce(RAW.into());

        assert_ne!(used.take(RAW), RAW);
    }

    #[test]
    fn a_retry_announces_the_ids_of_the_failed_attempt() {
        let used = used(&[RAW]);
        let mut ids = used.reply();
        let raws = [RAW, OTHER, OTHER];
        let first = raws.map(|raw| ids.announce(raw.to_owned()));
        ids.retract();

        assert_ne!(used.take(OTHER), OTHER, "{HELD}");
        assert_eq!(raws.map(|raw| ids.announce(raw.to_owned())), first);
    }

    #[test]
    fn a_retry_frees_only_what_its_failed_attempt_left() {
        let used = CallIds::default();
        let mut ids = used.reply();
        ids.announce(RAW.into());
        ids.announce(OTHER.into());
        ids.retract();

        ids.settle(&mut reply_of(&[RAW]));

        assert_eq!(used.take(OTHER), OTHER);
        assert_ne!(used.take(RAW), RAW);
    }

    #[test]
    fn parallel_subagents_never_share_an_id() {
        let used = CallIds::default();
        let ids: Vec<String> = thread::scope(|scope| {
            let takers: Vec<_> = (0..PARALLEL)
                .map(|_| scope.spawn(|| used.take(RAW)))
                .collect();
            takers
                .into_iter()
                .map(|taker| taker.join().unwrap())
                .collect()
        });

        let distinct: HashSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), PARALLEL, "{ONE_ID_EACH}");
    }
}
