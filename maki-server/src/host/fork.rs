//! A session made from the history of another one.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::session::{Resumed, StoredSession, tool_use_ids};
use maki_agent::{cut_size, owe_cut_answers};
use maki_protocol::{ApiError, Cursor, SessionId};
use maki_providers::Message;
use maki_storage::StateDir;
use maki_storage::sessions::SessionClaim;

use super::driver::Driver;
use super::history::{cut_at, name_stored};
use super::{LocalHost, blocking, internal, session_ref, storage_error};
use crate::persist::{remove_calls, unnamed_tasks};

/// A live session's history as its clients know it, each message under its
/// id, and the model it runs on.
#[derive(Clone)]
pub(super) struct Transcript {
    pub(super) messages: Vec<Message>,
    /// Where the session runs now.
    pub(super) cwd: PathBuf,
    /// What the last request measured, the context the clients see.
    pub(super) context_size: u32,
    pub(super) model: String,
    /// The live session's own copy, ahead of the disk.
    pub(super) kept: Option<Arc<StoredSession>>,
}

impl LocalHost {
    /// A fork of `source` as this host knows it: the history its live
    /// session announced, or the stored one when none is open here. It
    /// takes the id `id` proposes as a new session would.
    pub(super) async fn fork(
        &self,
        source: &SessionId,
        id: Option<SessionId>,
        cwd: Option<PathBuf>,
        at: Option<Cursor>,
    ) -> Result<(PathBuf, Resumed, SessionClaim), ApiError> {
        let (Resumed { id: reference, .. }, claim) = self.claim_new(id).await?;
        let live = match self.live(source) {
            Some(hosted) => Some(hosted.look(Driver::transcript).await?),
            None => None,
        };
        let storage = self.params.storage.clone();
        let source = source.clone();
        let (session, claim, cwd) =
            blocking(move || fork_stored(&source, live, cwd, at.as_ref(), claim, &storage))
                .await??;
        let resumed = Resumed::stored(reference, session);
        Ok((cwd, resumed, claim))
    }
}

/// Writes the fork of `source` cut at `at`, and says where it runs: `cwd`,
/// or where the source runs. A `live` source gives the history its clients
/// were told, which may be ahead of storage. It forks from the live
/// session's own copy, so tool outputs and meta that are not saved yet come
/// along too. A source that is only stored forks from storage, under the
/// ids a reopen gives it.
pub(super) fn fork_stored(
    source: &SessionId,
    live: Option<Transcript>,
    cwd: Option<PathBuf>,
    at: Option<&Cursor>,
    claim: SessionClaim,
    storage: &StateDir,
) -> Result<(StoredSession, SessionClaim, PathBuf), ApiError> {
    let source_id = session_ref(source)?.id();
    let (mut base, mut messages, ran_in, measured) = match live {
        Some(transcript) => {
            let ran_in = transcript.cwd;
            let base = match transcript.kept {
                Some(kept) => Arc::unwrap_or_clone(kept),
                None => match StoredSession::read_only(source_id, storage) {
                    Ok(stored) => stored,
                    Err(e) if e.is_not_found() => {
                        StoredSession::new(&transcript.model, &ran_in.to_string_lossy())
                    }
                    Err(e) => return Err(storage_error(source, &e)),
                },
            };
            // The copy may be behind the history, so the live measure is
            // the one that covers it.
            (base, transcript.messages, ran_in, transcript.context_size)
        }
        None => {
            let mut stored = StoredSession::read_only(source_id, storage)
                .map_err(|e| storage_error(source, &e))?;
            let mut messages = stored.drain_messages();
            name_stored(&mut messages, source_id);
            let ran_in = PathBuf::from(&stored.cwd);
            let measured = stored.meta.context_size;
            (stored, messages, ran_in, measured)
        }
    };
    let keep = cut_at(&messages, at, |message| message)?;
    let context_size = cut_size(&messages, keep, measured);
    let kept: HashSet<String> = messages[..keep].iter().flat_map(tool_use_ids).collect();
    // A live copy can be ahead of what its clients were told, and holds nothing
    // of a stored one, whose messages are all here.
    let gone: HashSet<String> = messages[keep..]
        .iter()
        .chain(base.messages())
        .flat_map(tool_use_ids)
        .filter(|call| !kept.contains(call))
        .collect();
    // Nothing runs in the copy, so no running work is among the roots.
    let roots = unnamed_tasks(&base, &gone);
    let (kept, cut) = messages.split_at(keep);
    let told_or_not = Arc::clone(base.shared_messages());
    owe_cut_answers(&mut base.meta, kept, cut.iter().chain(&*told_or_not));
    messages.truncate(keep);
    // Ahead of the fork, which can take its title from the first prompt.
    base.replace_messages(messages);
    let cwd = cwd.unwrap_or(ran_in);
    let mut fork = base
        .fork(claim.id(), &cwd.to_string_lossy(), storage)
        .map_err(|e| internal(&e))?;
    // The copy seeds its gauge from this, and the source's full size on a
    // shorter copy would compact it on its first prompt.
    fork.meta.context_size = context_size;
    if !gone.is_empty() {
        remove_calls(&mut fork, &gone, roots);
    }
    fork.save(&claim, storage).map_err(|e| internal(&e))?;
    Ok((fork, claim, cwd))
}
