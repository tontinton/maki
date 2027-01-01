use maki_protocol::{BtwId, BtwUpdate, ChunkKind};
use tokio::sync::mpsc::unbounded_channel;

use crate::components::btw_modal::BtwEvent;

use super::App;

impl App {
    /// The host answers it on the session's model and transcript, and the
    /// modal shows each update as it lands, see [`Self::btw_update`].
    pub(super) fn ask_btw(&mut self, question: &str) {
        let id = self.queue.tab.btw(question.to_owned());
        self.open_btw(id, question);
    }

    fn open_btw(&mut self, id: BtwId, question: &str) {
        let (tx, rx) = unbounded_channel();
        self.open_prompt(|app| app.btw_modal.open(question, rx));
        self.btw = Some((id, tx));
    }

    /// Has the host stop once nobody reads the answer.
    pub(super) fn hear_btw(&mut self, id: BtwId, update: BtwUpdate) {
        if !self.btw_update(&id, update) {
            self.queue.tab.cancel_btw(id);
        }
    }

    /// `false` once nobody reads the answer: the modal closed, or another
    /// question took its place. The host can stop answering then.
    fn btw_update(&mut self, id: &BtwId, update: BtwUpdate) -> bool {
        let Some((_, tx)) = self.btw.as_ref().filter(|(asked, _)| asked == id) else {
            return false;
        };
        let event = match update {
            BtwUpdate::Asked { .. } => return true,
            BtwUpdate::Chunk {
                kind: ChunkKind::Thinking,
                delta,
            } => BtwEvent::ThinkingDelta(delta),
            BtwUpdate::Chunk { delta, .. } => BtwEvent::TextDelta(delta),
            BtwUpdate::Done => BtwEvent::Done,
            BtwUpdate::Failed { message } => BtwEvent::Error(message),
        };
        let last = matches!(event, BtwEvent::Done | BtwEvent::Error(_));
        let listening = tx.send(event).is_ok();
        if last || !listening {
            self.btw = None;
        }
        listening
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;
    use crate::app::tests::test_app;

    const QUESTION: &str = "why sqlite?";
    const ASKED: &str = "btw-1";
    const OTHER: &str = "btw-2";

    fn id(raw: &str) -> BtwId {
        BtwId(raw.into())
    }

    /// An update of a question nobody shows any more tells the caller to
    /// stop it, so the host does not stream for nobody.
    #[test_case(ASKED, true, true ; "the_open_question_is_read")]
    #[test_case(OTHER, true, false ; "a_replaced_question_is_not")]
    #[test_case(ASKED, false, false ; "a_closed_modal_is_not")]
    fn an_update_reaches_only_the_question_shown(update_of: &str, open: bool, read: bool) {
        let mut app = test_app();
        app.open_btw(id(ASKED), QUESTION);
        if !open {
            app.btw_modal.close();
        }
        let chunk = BtwUpdate::Chunk {
            kind: ChunkKind::Text,
            delta: QUESTION.into(),
        };
        assert_eq!(app.btw_update(&id(update_of), chunk), read);
    }
}
