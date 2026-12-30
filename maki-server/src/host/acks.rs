//! The acks of a session's recent command keys, so a resent command gets
//! its first answer and acts once.

use std::collections::{HashMap, VecDeque};

use maki_protocol::{CommandAck, CommandKey};

pub(super) const ACK_CACHE_CAP: usize = 1024;

/// Past [`ACK_CACHE_CAP`] keys the oldest leaves, and a resend of it acts as a
/// new command.
#[derive(Default)]
pub(super) struct Acks {
    order: VecDeque<CommandKey>,
    kept: HashMap<CommandKey, CommandAck>,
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
