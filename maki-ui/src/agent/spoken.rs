//! What the agents of a tab say, ahead of what their host makes of it. Only tests hear it:
//! the model takes its picture of the truth from here, and the tab knows nothing of it.

use maki_agent::Envelope;
use maki_server::AttachingHost;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// By the number of the session that said it, as each host counts its runs anew.
type Said = (usize, Envelope);

pub(crate) struct Spoken {
    tx: UnboundedSender<Said>,
    pub(crate) rx: UnboundedReceiver<Said>,
    /// The number of the session the tab is on.
    pub(crate) session: usize,
}

/// One session, as [`Spoken`] hears it.
pub(super) struct Speaker {
    tx: UnboundedSender<Said>,
    session: usize,
}

impl Default for Spoken {
    fn default() -> Self {
        let (tx, rx) = unbounded_channel();
        Self { tx, rx, session: 0 }
    }
}

impl Spoken {
    /// The tab takes its next session on `host`.
    pub(super) fn listen(&mut self, host: &AttachingHost) {
        self.session += 1;
        let session = self.speaker();
        host.overhear(move |envelope| session.say(envelope.clone()));
    }

    pub(super) fn speaker(&self) -> Speaker {
        Speaker {
            tx: self.tx.clone(),
            session: self.session,
        }
    }
}

impl Speaker {
    pub(super) fn say(&self, envelope: Envelope) {
        let _ = self.tx.send((self.session, envelope));
    }
}
