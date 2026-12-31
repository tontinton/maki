#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod commands;
pub mod connection;
#[cfg(unix)]
pub mod daemon;
pub mod elicitation;
mod fresh_host;
mod front;
pub mod methods;
/// Only unix has hosts that serve it.
#[cfg_attr(not(unix), allow(dead_code, unused_imports))]
mod native;
mod outbox;
pub mod permissions;
mod pump;
pub mod remote_host;
pub mod router;
pub mod server;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod translate;

pub use outbox::{Outbox, is_for_a_plugin, is_unanswered};
pub use remote_host::{Dialer, LinkState, RemoteHost};
pub use router::RELAYED_ENV;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::CancelToken;
use maki_server::HostParams;

pub struct AcpParams {
    /// What the sessions run on, which plugins hear of them, and how the
    /// host treats them: `unattended_asks` from config, and `--no-commands`
    /// as `custom_commands`.
    pub host: HostParams,
    /// The canonical folder `maki acp` was launched in. One process serves one
    /// folder.
    pub launch_dir: PathBuf,
    /// The env a child `maki acp` for another folder starts with: the process
    /// env from before any `.env` was loaded, so this folder's `.env` never
    /// leaks into another project.
    pub child_env: Vec<(OsString, OsString)>,
    /// `false` in a child started by the relay ([`RELAYED_ENV`]): it runs every
    /// session itself, whatever its folder, so relaying never recurses.
    pub relay: bool,
    /// `false` keeps every tool call blocking. Otherwise calls can move to the
    /// background and their results ride the next prompt. The server is long
    /// lived, so it never waits for them: closing the session stops them.
    pub background: bool,
    /// Firing it shuts the server down as end of input does, without waiting
    /// for the client to close stdin.
    pub stop: CancelToken,
}

/// `maki acp --attach`.
pub struct AttachParams {
    /// Reaches the host of `launch_dir`, whose sessions outlive this process.
    pub dialer: Arc<dyn Dialer>,
    /// The canonical folder the editor started this process in. A child serves each other
    /// one, as for [`AcpParams`], and dials that folder's host.
    pub launch_dir: PathBuf,
    /// See [`AcpParams::child_env`].
    pub child_env: Vec<(OsString, OsString)>,
    /// See [`AcpParams::relay`].
    pub relay: bool,
    /// `false` keeps every tool call blocking.
    pub background: bool,
    /// Ends the client's input, as a closed stdin does.
    pub stop: CancelToken,
}

pub async fn run(params: AcpParams) -> color_eyre::Result<()> {
    server::serve(params).await
}

pub async fn attach(params: AttachParams) -> color_eyre::Result<()> {
    server::attach(params).await
}
