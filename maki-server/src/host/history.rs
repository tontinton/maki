//! How the messages of a stored session are named, and where a history may be cut.

use std::collections::HashSet;

use maki_agent::History;
use maki_protocol::{ApiError, Cursor, CursorSide, RejectCode, last_cut};
use maki_providers::Message;
use maki_storage::id::MakiId;

use super::{mint, rejected};

pub(super) const UNKNOWN_MESSAGE: &str = "the cursor names no message this session committed";
const CUT_AT_A_CALL: &str = "the cursor cuts between a tool call and its result";
/// Joins a session id and a place in its history into the id of a message
/// stored before the host kept ids. Minted ids are base58, which has no
/// dash, so the two never meet.
pub(super) const STORED_ID_SEPARATOR: &str = "-";

/// How many of `messages` a cut at `at` keeps, each read as `message`
/// reads it. A cut never splits a tool call from its result, and `None`
/// cuts at the [`last_cut`].
pub(super) fn cut_at<T>(
    messages: &[T],
    at: Option<&Cursor>,
    message: impl Fn(&T) -> &Message,
) -> Result<usize, ApiError> {
    let Some(at) = at else {
        return Ok(last_cut(messages, message));
    };
    let index = messages
        .iter()
        .position(|held| message(held).message_id.as_ref() == Some(&at.message.0))
        .ok_or_else(|| rejected(RejectCode::InvalidCursor, UNKNOWN_MESSAGE))?;
    let keep = match &at.side {
        CursorSide::Before => index,
        CursorSide::After => index + 1,
    };
    if keep > 0 && message(&messages[keep - 1]).has_tool_calls() {
        return Err(rejected(RejectCode::CursorNotCuttable, CUT_AT_A_CALL));
    }
    Ok(keep)
}

/// The history a session opens with from `messages` as stored. They are
/// named by [`name_stored`] before the restore repairs them, so the names
/// follow the file and every holder of it reads them alike. What the repair
/// adds is named fresh, so the host and the agent know every message by
/// one id.
pub(super) fn opened_history(mut messages: Vec<Message>, session: MakiId) -> Vec<Message> {
    name_stored(&mut messages, session);
    let mut restored = History::restored(messages).into_vec();
    for message in restored.iter_mut().filter(|m| m.message_id.is_none()) {
        message.message_id = Some(mint());
    }
    restored
}

/// Names the messages a session stored before ids were kept, see
/// [`stored_message_id`], so every reopen gives the same ids and the next
/// save stores them.
pub(super) fn name_stored(messages: &mut [Message], session: MakiId) {
    let names: Vec<Option<String>> = {
        let taken = taken_names(messages);
        messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                message
                    .message_id
                    .is_none()
                    .then(|| unused_name(&taken, session, index))
            })
            .collect()
    };
    for (message, name) in messages.iter_mut().zip(names) {
        if name.is_some() {
            message.message_id = name;
        }
    }
}

/// The id the message at `index` of `messages` goes by: its own, or for one
/// stored before ids were kept `<session>-<index>`, its place in the file.
/// A name another message holds is never given twice, so a file that mixes
/// both gets the first free `-<n>` after it instead. `session` is the
/// canonical id, not how the client wrote it: a UUID and its base58 form
/// name the same session and must give the same message ids.
pub fn stored_message_id(messages: &[Message], session: MakiId, index: usize) -> Option<String> {
    let message = messages.get(index)?;
    Some(match &message.message_id {
        Some(id) => id.clone(),
        None => unused_name(&taken_names(messages), session, index),
    })
}

fn taken_names(messages: &[Message]) -> HashSet<&str> {
    messages
        .iter()
        .filter_map(|message| message.message_id.as_deref())
        .collect()
}

fn unused_name(taken: &HashSet<&str>, session: MakiId, index: usize) -> String {
    let base = format!("{session}{STORED_ID_SEPARATOR}{index}");
    let mut name = base.clone();
    let mut suffix = 0;
    while taken.contains(name.as_str()) {
        suffix += 1;
        name = format!("{base}{STORED_ID_SEPARATOR}{suffix}");
    }
    name
}
