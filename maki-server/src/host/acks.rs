//! The acks of a session's recent command keys, so a resent command gets
//! its first answer and acts once.

use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Write as _};
use std::hash::{DefaultHasher, Hasher};

use maki_protocol::{ApiError, Command, CommandAck, CommandKey, RejectCode};

use super::rejected;

pub(super) const ACK_CACHE_CAP: usize = 1024;
const KEY_REUSED: &str = "the key was sent before with another command";

/// Holds a digest of each command, never the command, so a long prompt
/// costs a `u64` here. Past [`ACK_CACHE_CAP`] keys the oldest leaves, and a
/// resend of it acts as a new command.
#[derive(Default)]
pub(super) struct Acks {
    order: VecDeque<CommandKey>,
    kept: HashMap<CommandKey, (u64, CommandAck)>,
}

impl Acks {
    /// `None` for a key it does not keep.
    pub(super) fn resend(
        &self,
        key: &CommandKey,
        digest: u64,
    ) -> Option<Result<CommandAck, ApiError>> {
        let (sent, ack) = self.kept.get(key)?;
        Some(if *sent == digest {
            Ok(ack.clone())
        } else {
            Err(key_reused())
        })
    }

    pub(super) fn keep(&mut self, key: CommandKey, digest: u64, ack: CommandAck) {
        if self.order.len() == ACK_CACHE_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.kept.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.kept.insert(key, (digest, ack));
    }
}

pub(super) fn key_reused() -> ApiError {
    rejected(RejectCode::KeyReused, KEY_REUSED)
}

/// What a resend must match. It lives one epoch in one process, so the
/// `Debug` form is enough.
pub(super) fn digest(command: &Command) -> u64 {
    let mut hashing = Hashing(DefaultHasher::new());
    let _ = write!(hashing, "{command:?}");
    hashing.0.finish()
}

/// Hashes what is written into it, so a digest allocates nothing.
struct Hashing(DefaultHasher);

impl fmt::Write for Hashing {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.write(text.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_key_leaves_the_ack_cache_first() {
        let mut acks = Acks::default();
        let sent = digest(&Command::EndInput);
        for nth in 0..=ACK_CACHE_CAP {
            acks.keep(CommandKey(nth.to_string()), sent, CommandAck::Accepted);
        }
        assert_eq!(acks.resend(&CommandKey(0.to_string()), sent), None);
        assert_eq!(
            acks.resend(&CommandKey(ACK_CACHE_CAP.to_string()), sent),
            Some(Ok(CommandAck::Accepted))
        );
    }
}
