//! The acks of a session's recent command keys, so a resent command gets
//! its first answer and acts once, also while that answer waits for something.

use std::collections::{HashMap, VecDeque};

use maki_protocol::{ApiError, CommandAck, CommandKey};
use tokio::sync::oneshot;

pub(super) const ACK_CACHE_CAP: usize = 1024;

pub(super) type Reply = oneshot::Sender<Result<CommandAck, ApiError>>;

/// Past [`ACK_CACHE_CAP`] keys the oldest leaves, and a resend of it acts as a
/// new command.
#[derive(Default)]
pub(super) struct Acks {
    order: VecDeque<CommandKey>,
    kept: HashMap<CommandKey, CommandAck>,
    /// The commands that are acked later than those behind them, and who waits for that:
    /// more than one once a command was sent again.
    pending: Vec<(CommandKey, Vec<Reply>)>,
}

impl Acks {
    /// `None` for a key it does not keep.
    pub(super) fn resend(&self, key: &CommandKey) -> Option<CommandAck> {
        self.kept.get(key).cloned()
    }

    pub(super) fn keep(&mut self, key: CommandKey, ack: CommandAck) {
        if self.order.len() == ACK_CACHE_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.kept.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.kept.insert(key, ack);
    }

    pub(super) fn is_pending(&self, key: &CommandKey) -> bool {
        self.pending.iter().any(|(begun, _)| begun == key)
    }

    /// `key` is acked by [`Self::done`].
    pub(super) fn begin(&mut self, key: CommandKey) {
        self.pending.push((key, Vec::new()));
    }

    /// Hands `reply` back if `key` is not pending here.
    pub(super) fn wait(&mut self, key: &CommandKey, reply: Reply) -> Option<Reply> {
        match self.pending.iter_mut().find(|(begun, _)| begun == key) {
            Some((_, replies)) => replies.push(reply),
            None => return Some(reply),
        }
        None
    }

    /// A refusal is not kept, so its command acts again if it is sent again.
    pub(super) fn done(&mut self, key: CommandKey, acked: Result<CommandAck, ApiError>) {
        if let Some(at) = self.pending.iter().position(|(begun, _)| *begun == key) {
            for reply in self.pending.remove(at).1 {
                let _ = reply.send(acked.clone());
            }
        }
        if let Ok(ack) = acked {
            self.keep(key, ack);
        }
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const KEY: &str = "k-1";

    #[test]
    fn the_oldest_key_leaves_the_ack_cache_first() {
        let mut acks = Acks::default();
        for nth in 0..=ACK_CACHE_CAP {
            acks.keep(CommandKey(nth.to_string()), CommandAck::Accepted);
        }
        assert_eq!(acks.resend(&CommandKey(0.to_string())), None);
        assert_eq!(
            acks.resend(&CommandKey(ACK_CACHE_CAP.to_string())),
            Some(CommandAck::Accepted)
        );
    }

    #[test_case(Ok(CommandAck::Accepted) ; "an_ack_that_is_kept")]
    #[test_case(Err(ApiError::Unsupported { feature: KEY.into() }) ; "a_refusal_that_is_not")]
    fn everybody_who_waits_hears_how_a_command_went(acked: Result<CommandAck, ApiError>) {
        let mut acks = Acks::default();
        let key = CommandKey(KEY.into());
        acks.begin(key.clone());
        let mut waiting = [(); 2].map(|()| {
            let (reply, answer) = oneshot::channel();
            assert!(acks.wait(&key, reply).is_none());
            answer
        });
        assert!(acks.is_pending(&key));

        acks.done(key.clone(), acked.clone());
        for answer in &mut waiting {
            assert_eq!(answer.try_recv().as_ref(), Ok(&acked));
        }
        assert!(!acks.is_pending(&key));
        assert_eq!(acks.resend(&key), acked.ok());
    }
}
