//! What a client gets of a catch-up event that fits no line. It cannot come back for
//! the event as it does for a live one, since every catch-up would hold it again.

use std::sync::Arc;

use maki_protocol::{CommittedMessage, SessionEvent, ToolCall, ToolOutput};
use maki_providers::{ContentBlock, Message, MessageKind};
use maki_server::DEFAULT_RETAINED_BYTES;
use serde::Serialize;

use crate::connection::MAX_LINE_BYTES;

const MIB: usize = 1024 * 1024;
/// What a line says around the event it carries, at most.
const ENVELOPE_BYTES: usize = 1024;
/// A part up to this size stays as it is.
const KEPT_BYTES: usize = 64 * 1024;

/// A live event too long for a line ends its stream, and the client resumes. If the log
/// still held the event, that would replay it for ever.
const _: () = assert!(DEFAULT_RETAINED_BYTES + ENVELOPE_BYTES <= MAX_LINE_BYTES);

/// `event`, of `bytes` on the line, with a text in place of what makes it long. The ids
/// stay, since later events go on from them.
pub(super) fn shortened(event: SessionEvent, bytes: usize) -> SessionEvent {
    match event {
        SessionEvent::HistoryReset {
            keep_through,
            messages,
        } => SessionEvent::HistoryReset {
            keep_through,
            messages: messages.into_iter().map(short_message).collect(),
        },
        SessionEvent::ToolCall { call } => SessionEvent::ToolCall {
            call: short_call(call),
        },
        _ => left_out(bytes),
    }
}

/// For an event no part of which may change. Of a queue, for one, a daemon sends the
/// prompts it read to the next worker, and that must never run a text of ours.
pub(super) fn left_out(bytes: usize) -> SessionEvent {
    SessionEvent::Notice {
        text: named("a part of this session", bytes),
    }
}

fn short_message(told: CommittedMessage) -> CommittedMessage {
    let bytes = size(&told);
    if bytes <= KEPT_BYTES {
        return told;
    }
    let CommittedMessage { id, message } = told;
    let message = Message {
        role: message.role,
        content: vec![ContentBlock::Text {
            text: named("a message", bytes),
        }],
        // An empty one hides the message, and it stays hidden.
        display_text: message.display_text.filter(String::is_empty),
        kind: match message.kind {
            MessageKind::Turn => MessageKind::Turn,
            _ => MessageKind::Observation,
        },
        created_at: message.created_at,
        compaction: message.compaction,
        message_id: message.message_id,
        ..Message::default()
    };
    CommittedMessage { id, message }
}

fn short_call(mut call: ToolCall) -> ToolCall {
    call.raw_input.take_if(|input| size(input) > KEPT_BYTES);
    if let Some(output) = &mut call.output {
        let bytes = size(&**output);
        if bytes > KEPT_BYTES {
            *output = Arc::new(ToolOutput {
                text: named("an output", bytes),
                content: None,
                instructions: Vec::new(),
                images: Vec::new(),
            });
        }
    }
    call
}

fn named(what: &str, bytes: usize) -> String {
    format!(
        "[{what} is left out here: its {} MiB are more than the connection takes at once]",
        bytes.div_ceil(MIB)
    )
}

fn size(part: &impl Serialize) -> usize {
    serde_json::to_vec(part).map_or(0, |json| json.len())
}

#[cfg(test)]
mod tests {
    use maki_protocol::MessageId;
    use test_case::test_case;

    use super::*;

    const ID: &str = "m-1";
    const LETTER: &str = "x";

    /// What a transcript hides, the stand-in does not show.
    #[test_case(Message::user, true, false ; "a_prompt")]
    #[test_case(Message::synthetic, false, false ; "one_with_nothing_to_display")]
    #[test_case(Message::observation, true, true ; "an_observation")]
    fn a_stand_in_shows_as_the_message_did(
        said: fn(String) -> Message,
        has_text: bool,
        is_observation: bool,
    ) {
        let told = CommittedMessage {
            id: MessageId(ID.into()),
            message: said(LETTER.repeat(KEPT_BYTES)),
        };

        let short = short_message(told);

        assert_eq!(short.id.0, ID);
        assert!(size(&short) < KEPT_BYTES);
        assert_eq!(short.message.user_text().is_some(), has_text);
        let kind = short.message.kind;
        assert_eq!(kind == MessageKind::Observation, is_observation);
    }
}
