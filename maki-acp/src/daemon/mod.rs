//! One host process per folder, `maki host DIR`, that keeps its sessions running with no
//! client attached. Clients of this user reach it on a socket ([`socket`]) and start it
//! when none runs ([`start`]). What a host does with them is in [`host`], and how it gets to
//! their ssh agent in [`agent`].

mod agent;
mod host;
mod socket;
mod start;
#[cfg(test)]
mod tests;

pub use agent::{AGENT_VAR, use_lent_agent};
pub use host::{IDLE_LIMIT, Listening};
pub use socket::{Holder, Place, SocketError};
pub use start::{HOST_COMMAND, Launcher, SOCKET_FLAG, StartError, canonical, say_started};

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use color_eyre::eyre::{Context, bail};
use maki_agent::child_guard::sigkill_process_group;
use maki_protocol::{Ending, ListFilter, SessionSummary};
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, copy};
use tokio::net::UnixStream;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::connection::{Connection, Handler};
use crate::native::{ANOTHER_WIRE, LIST, Listed};
use crate::remote_host::{Dialed, Dialer, Unreached, no_host};
use crate::router::{SHUTDOWN_GRACE, quoted};

/// What a host says of itself. The `SessionApi` has no word for work in the background, and
/// only makis ask. A maki of any wire asks one of any other, so neither this nor what is in
/// [`Wants`] and [`Status`] ever changes. Fields may join `Status`.
pub(crate) const STATUS: &str = "maki/host/status";
const HOST_PEER: &str = "the maki host";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// A first start may install plugins before the host answers.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a host may take to say something of itself.
const ASK_LIMIT: Duration = Duration::from_secs(2);
const SILENT: &str = "it does not answer";
/// For the last word of a host to a client that is done.
const PARTING_LIMIT: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(50);
/// How long a killed host may take to be gone.
const KILL_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub version: String,
    pub folder: PathBuf,
    pub sessions: usize,
    /// Whether it has work that keeps it up with no client.
    pub is_busy: bool,
    /// The titles of the sessions its disk refused, for which it is busy too.
    #[serde(default)]
    pub unsaved: Vec<String>,
}

impl Status {
    /// What it says to [`Wants::EndIfIdle`].
    pub(crate) fn ending(self) -> Ending {
        match (self.is_busy, self.unsaved.is_empty()) {
            (false, _) => Ending::Ends,
            (true, true) => Ending::Works,
            (true, false) => Ending::Unsaved(self.unsaved),
        }
    }
}

/// The params of [`STATUS`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "wants")]
pub(crate) enum Wants {
    Status,
    /// The host ends too, if its answer says that it is not busy. Asked and done by the host
    /// in one step, so no run starts in between.
    EndIfIdle,
}

/// Dials the host of a folder on this machine, and starts it when none runs.
pub struct HostDialer {
    launcher: Launcher,
    place: Place,
    folder: PathBuf,
    /// Lent for as long as this is there.
    _agent: Option<AbortOnDropHandle<()>>,
}

impl HostDialer {
    /// `folder` is canonical.
    pub fn new(launcher: Launcher, place: Place, folder: PathBuf) -> Self {
        Self {
            _agent: launcher.lend_agent(&place),
            launcher,
            place,
            folder,
        }
    }
}

#[async_trait]
impl Dialer for HostDialer {
    async fn dial(&self, is_redial: bool) -> Result<Dialed, Unreached> {
        let reached = self.launcher.reach(&self.place, &self.folder, !is_redial);
        let stream = reached.await.map_err(|error| {
            let why = no_host(&error);
            match error {
                StartError::Socket(error) if error.is_unsafe() => Unreached::Refused(why),
                _ => Unreached::Failed(why),
            }
        })?;
        let (reader, writer) = stream.into_split();
        Ok((Box::new(reader), Box::new(writer)))
    }

    fn handshake_timeout(&self, _is_redial: bool) -> Duration {
        HANDSHAKE_TIMEOUT
    }

    fn ways_out(&self) -> String {
        let folder = quoted(&self.folder.to_string_lossy());
        format!(
            "One of them is from before an update. Once no run needs that host any more, start maki again, which gets a new one. To end the host now, which saves its sessions and cuts off its runs:\n  maki serve stop {folder}\nThen start maki again"
        )
    }
}

/// Carries the bytes of one client to its host and back, until the host said its last word,
/// which it does soon after the client's input ended. A side that went away, like a dropped ssh
/// link, is no failure: the host keeps the client's runs and lets it rebind.
pub async fn carry(
    (mut from_client, mut to_client): (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
    (mut from_host, mut to_host): (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
) {
    let up = async move {
        let sent = copy(&mut from_client, &mut to_host).await;
        // Ends the input of the host, also where that is a pipe, which no shutdown closes.
        drop(to_host);
        sent
    };
    let down = async {
        let sent = copy(&mut from_host, &mut to_client).await;
        let _ = to_client.shutdown().await;
        sent
    };
    tokio::pin!(up, down);
    let ended = tokio::select! {
        ended = &mut down => ended,
        sent = &mut up => match sent {
            Ok(_) => timeout(PARTING_LIMIT, down).await.unwrap_or_else(|late| Err(late.into())),
            Err(error) => Err(error),
        },
    };
    if let Err(error) = ended {
        debug!(%error, "a side of the bridge went away");
    }
}

/// What the host at `place` says of itself. An error if it does not answer in time, like
/// one that still loads its plugins.
pub async fn status(place: &Place) -> color_eyre::Result<Status> {
    ask(place, STATUS, Wants::Status).await
}

/// The sessions that run in the host at `place`.
pub async fn live_sessions(place: &Place) -> color_eyre::Result<Vec<SessionSummary>> {
    let holder = place.holder().await;
    if holder.is_some_and(|holder| !holder.is_of_this_wire()) {
        bail!("it {ANOTHER_WIRE}");
    }
    let live = ListFilter {
        live_only: true,
        ..ListFilter::default()
    };
    let Listed { sessions } = ask(place, LIST, live).await?;
    Ok(sessions)
}

/// Ends the host at `place` unless it has work, and returns once it saved its sessions.
pub async fn stop_if_idle(place: &Place) -> color_eyre::Result<Ending> {
    let status = ask(place, STATUS, Wants::EndIfIdle).await?;
    is_ended(place, status).await
}

/// [`stop_if_idle`] for the very host behind `stream`, never one that took its place.
async fn renew(place: &Place, stream: UnixStream) -> color_eyre::Result<Ending> {
    let status = ask_on(stream, STATUS, Wants::EndIfIdle).await?;
    is_ended(place, status).await
}

async fn is_ended(place: &Place, status: Status) -> color_eyre::Result<Ending> {
    let pid = status.pid;
    let ending = status.ending();
    if ending == Ending::Ends && !is_gone_within(place, pid, SHUTDOWN_GRACE).await {
        bail!("the host does not end, see {}", place.log().display());
    }
    Ok(ending)
}

/// Ends the host at `place` whatever it does, and returns once its process is gone. One
/// that hangs is killed with its group. The pid in the lock file is only used once the
/// socket answered, so a pid that somebody else has by now is never hit.
pub async fn stop(place: &Place) -> color_eyre::Result<()> {
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    let mut asked = None;
    while let Some(holder) = place.holder().await {
        // A client was quick to start the next one.
        if asked.is_some_and(|asked| asked != holder.pid) {
            break;
        }
        if asked.is_none() && socket::connect(place.socket()).await.is_ok() {
            if let Some(pid) = as_pid(holder.pid)
                && let Err(error) = kill_process(pid, Signal::TERM)
            {
                debug!(%error, "the host ended by itself");
            }
            asked = Some(holder.pid);
        }
        if Instant::now() < deadline {
            sleep(STOP_POLL).await;
            continue;
        }
        if let Some(pid) = asked {
            warn!(pid, limit = ?SHUTDOWN_GRACE, "the host outlived SIGTERM, killing it");
            sigkill_process_group(pid);
            if is_gone_within(place, pid, KILL_GRACE).await {
                break;
            }
        }
        bail!(
            "the host of {} (pid {}) does not end",
            holder.folder.display(),
            holder.pid
        );
    }
    // It lets go of the lock before it is done with its plugins.
    if let Some(pid) = asked {
        let exited = async {
            while is_alive(pid) {
                sleep(STOP_POLL).await;
            }
        };
        let _ = timeout(KILL_GRACE, exited).await;
    }
    Ok(())
}

fn is_alive(pid: u32) -> bool {
    as_pid(pid).is_some_and(|pid| test_kill_process(pid).is_ok())
}

fn as_pid(pid: u32) -> Option<Pid> {
    i32::try_from(pid).ok().and_then(Pid::from_raw)
}

async fn is_gone_within(place: &Place, pid: u32, limit: Duration) -> bool {
    let gone = async {
        while place.holder().await.is_some_and(|holder| holder.pid == pid) {
            sleep(STOP_POLL).await;
        }
    };
    timeout(limit, gone).await.is_ok()
}

async fn ask<T: DeserializeOwned>(
    place: &Place,
    method: &str,
    params: impl Serialize,
) -> color_eyre::Result<T> {
    let asked = async {
        let stream = socket::connect(place.socket()).await?;
        let Some(stream) = start::greeted(stream).await else {
            bail!("it is stopping");
        };
        ask_on(stream, method, params).await
    };
    timeout(ASK_LIMIT, asked).await.context(SILENT)?
}

/// With no `initialize`, as the host may be of another wire.
async fn ask_on<T: DeserializeOwned>(
    stream: UnixStream,
    method: &str,
    params: impl Serialize,
) -> color_eyre::Result<T> {
    let (reader, writer) = stream.into_split();
    let conn = Connection::new(HOST_PEER, reader, writer, |_| Quiet);
    let params = serde_json::to_value(params)?;
    let answer = timeout(ASK_LIMIT, conn.request(method, params)).await;
    conn.close();
    let answer = answer.context(SILENT)?.context("ask the host")?;
    Ok(serde_json::from_value(answer)?)
}

/// Takes nothing from the host but answers.
struct Quiet;

impl Handler for Quiet {}
