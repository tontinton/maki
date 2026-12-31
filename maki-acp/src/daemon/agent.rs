//! Lends a host the ssh agent of its clients, so `git push` works in a run as it does after
//! `ssh`. The host knows a socket beside its own, by a name that stays. The client that came
//! last listens there, for as long as it runs, and passes on to its agent what comes in.
//!
//! A link to the agent would be shorter and unsafe. sshd makes that socket in `/tmp`, where
//! another user can put his own at the same path once the client is gone. An ssh with
//! `AddKeysToAgent` would hand him a key.

use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::copy_bidirectional;
use tokio::net::UnixStream;
use tokio::task::JoinSet;
use tokio::time::interval;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use super::socket::{Bound, Place, SocketError, check_peer, connect, listen_as_agent, own_uid};

pub(super) const AGENT_VAR: &str = "SSH_AUTH_SOCK";
/// How soon a client that is still there takes over from a later one that left.
pub(super) const RETAKE_POLL: Duration = Duration::from_secs(5);
/// On macOS launchd listens for the agent, and root gets to any agent anyway.
const ROOT_UID: u32 = 0;

/// Has the runs of this host ask the agents of its clients, unless a profile named another
/// one. For the start of a host, as it changes the env.
pub fn use_lent_agent(place: &Place) {
    if env::var_os(AGENT_VAR).is_none_or(|agent| agent.is_empty()) {
        // SAFETY: the host has not started anything yet that reads or changes the env.
        unsafe { env::set_var(AGENT_VAR, place.agent()) };
    }
}

/// Until the handle is dropped. `None` if the socket cannot be made, which costs no more
/// than the agent.
pub(super) fn lend(place: &Place, agent: &Path) -> Option<AbortOnDropHandle<()>> {
    match listen_as_agent(place) {
        Ok(bound) => {
            let relay = relay(place.clone(), agent.into(), bound);
            Some(AbortOnDropHandle::new(tokio::spawn(relay)))
        }
        Err(error) => {
            warn!(%error, "the host cannot use the ssh agent");
            None
        }
    }
}

async fn relay(place: Place, agent: PathBuf, mut bound: Bound) {
    let mut checks = interval(RETAKE_POLL);
    let mut open = JoinSet::new();
    loop {
        tokio::select! {
            accepted = bound.listener.accept() => match accepted {
                Ok((asks, _)) => {
                    open.spawn(pass_on(asks, agent.clone()));
                }
                Err(error) => {
                    warn!(%error, "could not accept a connection to the ssh agent");
                    checks.tick().await;
                }
            },
            Some(passed) = open.join_next() => if let Ok(Err(error)) = passed {
                debug!(%error, "a connection to the ssh agent failed");
            },
            _ = checks.tick() => if let Some(again) = retake(&place, &bound).await {
                bound = again;
            },
        }
    }
}

/// The name again, if the client that took it from `bound` is gone, however that ended.
async fn retake(place: &Place, bound: &Bound) -> Option<Bound> {
    if bound.is_own() {
        return None;
    }
    let lent = connect(&place.agent()).await;
    if !lent.is_err_and(|error| error.is_absent()) {
        return None;
    }
    listen_as_agent(place).ok()
}

/// An agent looks at who asks, and all it sees here is this process. So that is checked for
/// it, and so is the agent, whose path may be somebody else's by now.
async fn pass_on(mut asks: UnixStream, agent: PathBuf) -> color_eyre::Result<()> {
    let own = own_uid();
    check_peer(asks.peer_cred()?.uid(), own)?;
    let mut answers = UnixStream::connect(&agent).await?;
    let peer = answers.peer_cred()?.uid();
    if peer != own && peer != ROOT_UID {
        let path = agent;
        return Err(SocketError::ForeignHost { path, peer, own }.into());
    }
    copy_bidirectional(&mut asks, &mut answers).await?;
    Ok(())
}
