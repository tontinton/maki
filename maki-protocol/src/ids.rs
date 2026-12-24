use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! id {
    ($(#[$doc:meta])* $name:ident($inner:ty) $(, $extra:ident)*) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize $(, $extra)*)]
        #[serde(transparent)]
        pub struct $name(pub $inner);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

id!(
    /// A `MakiId` in its base58 form, the id sessions already have on disk.
    SessionId(String)
);
id!(
    /// What a `Cursor` points at. Stable across replays and reopens: the
    /// host keeps it in the stored message. A prompt's message has its
    /// `QueueItemId`.
    MessageId(String)
);
id!(
    /// Minted by the host and never reused, even across host restarts, so a
    /// stale `CancelTarget::Run` misses instead of stopping a newer run.
    RunId(String)
);
id!(
    /// The provider's `tool_use` id.
    ToolCallId(String)
);
id!(
    /// The `CommandKey` of the command that queued the item, or an id the
    /// host minted for an item it queued itself. Unique in its session.
    QueueItemId(String)
);
id!(
    /// Minted by the host and never reused, so an answer to a stale ask
    /// cannot land on a new one after a restart.
    AskId(String)
);
id!(
    /// A plugin buffer. Several windows can show one, and its lines change
    /// in all of them at once.
    BufId(u32),
    Copy
);
id!(
    /// One plugin window, minted by the host at each open and never reused
    /// while it runs, so a late event for a closed window never reaches a
    /// newer one on the same buffer.
    WinId(u32),
    Copy
);
id!(
    /// Picked by the client, like a `CommandKey`, so it can show the answer
    /// before the host has acknowledged the question.
    BtwId(String)
);
id!(
    /// The `CommandKey` of the `Command::Shell` that started it, so its sender
    /// knows it before the ack. The message that tells the model of the result
    /// has it as its `MessageId`.
    ShellId(String)
);
id!(
    /// Picked by the client for each command and unique in its session. A
    /// resend under the same key gets the first ack back and changes nothing.
    CommandKey(String)
);
id!(
    /// Position in a root session's event log, shared by its descendants.
    /// Starts over with each `LogEpoch`, so it means nothing without one.
    Seq(u64),
    Copy
);
id!(
    /// Minted by the host each time it starts serving a session's log, so a
    /// `Seq` from before a restart is never read against the new log.
    LogEpoch(String)
);
id!(
    /// Minted by the host and never reused, even across host restarts, so a
    /// logged `Sequenced::by` names one client forever.
    SubscriptionId(String)
);
