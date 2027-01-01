//! How the clients of a host reach it: on this machine, by ssh, docker or podman, which run
//! `maki attach --stdio` there, or on a port, whose listener does (`port.rs`). The host of a
//! folder is started when none runs.

use std::env;
use std::path::{self, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use color_eyre::Result;
use color_eyre::eyre::{Context, Report, bail};
use maki_acp::daemon::{self, HostDialer, Launcher, Place, canonical};
use maki_acp::{AttachParams, Dialer, RELAYED_ENV, RemoteHost};
use maki_protocol::ApiError;
use maki_storage::StateDir;
use tokio::io::{AsyncWriteExt, stdin, stdout};

use super::link::{CommandDialer, SessionFolder, ask_there};
use super::serve::{self, ClientSettings};
use super::way::{Way, without_a_bridge};
use super::{knock, port};
use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::remote::{Machine, Target};
use crate::{project_trust, setup};

/// `EX_CONFIG`, which no shell, ssh, docker or podman exits with by itself.
pub(super) const OPEN_QUESTION_EXIT_CODE: i32 = 78;
pub(super) const UNREACHABLE: &str = "reach the maki host on";
const NO_EXECUTABLE: &str = "find the maki executable";
const NO_FOLDER: &str =
    "the session has no folder to work in. Name one behind the host, like `box:src/app`";
pub(super) const CWD_GONE: &str = "read the current directory";

/// What a client of a host starts from.
pub(super) struct Client {
    pub(super) launcher: Launcher,
    pub(super) settings: ClientSettings,
}

impl Client {
    pub(super) async fn load(no_jit: bool) -> Result<Self> {
        // Before any config could add to the env.
        let launcher = launcher()?;
        let settings = serve::client_settings(no_jit).await?;
        Ok(Self { launcher, settings })
    }

    /// A client that runs a session logs as a session of `here` does.
    pub(super) fn log_to(&self, here: &Path) {
        setup::init_reports(&self.settings.storage, &self.settings.telemetry, here);
    }

    /// `folder` is canonical.
    fn local_dialer(&self, storage: &StateDir, folder: PathBuf) -> Result<Arc<dyn Dialer>> {
        let place = Place::of(storage, &folder)?;
        let dialer = HostDialer::new(self.launcher.clone(), place, folder);
        Ok(Arc::new(dialer))
    }

    /// For the TUI, which goes on without its host. The command has the terminal until this
    /// returns, so a password prompt of ssh reaches the user, and so does the trust question
    /// of `folder` if he `can_answer`. Nothing it says after that does, so the screen may be
    /// drawn from then on.
    pub(super) async fn connect_to_stay(
        &self,
        target: &Target,
        folder: &Path,
        can_answer: bool,
    ) -> Result<RemoteHost> {
        let way = match &target.machine {
            Machine::Local => {
                let folder = canonical(folder)?;
                let storage = setup::state_dir()?;
                if can_answer {
                    self.ask_here(&storage, &folder).await?;
                }
                let dialer = self.local_dialer(&storage, folder)?;
                return reached(target, RemoteHost::connect_to_stay(dialer).await);
            }
            Machine::Ssh(host) => Way::Ssh(host.clone()),
            Machine::Container(engine, name) => Way::Exec(*engine, name.clone()),
            // It asks no trust question, as it has no terminal there. The chat names the
            // files that stay out.
            Machine::Port(address) => {
                let state = setup::state_dir()?;
                let dialer = port::open(&state, address, folder).await;
                let dialer = dialer.with_context(|| format!("{UNREACHABLE} {target}"))?;
                return reached(target, RemoteHost::connect_to_stay(Arc::new(dialer)).await);
            }
        };
        let hushed = Arc::new(AtomicBool::new(false));
        let dialer = |asks| {
            let session = SessionFolder {
                path: folder.to_owned(),
                asks,
            };
            let hushed = Arc::clone(&hushed);
            Arc::new(CommandDialer::new(way.clone(), session, hushed))
        };
        let first = dialer(can_answer);
        let dials = Arc::clone(&first);
        let mut connected = RemoteHost::connect_to_stay(dials).await;
        if connected.is_err()
            && let Some(code) = first.unheard().await
        {
            if can_answer && code == OPEN_QUESTION_EXIT_CODE {
                ask_there(&way, folder).await?;
                connected = RemoteHost::connect_to_stay(dialer(false)).await;
            } else if let Some(way_out) = without_a_bridge(&way, code) {
                bail!(way_out);
            }
        }
        let connected = reached(target, connected)?;
        hushed.store(true, Ordering::Release);
        Ok(connected)
    }

    async fn ask_here(&self, storage: &StateDir, folder: &Path) -> Result<()> {
        if project_trust::has_open_question(storage, folder, &self.settings.trust)
            && let Some(root) = project_trust::ask(storage, folder)?
        {
            serve::renew_under(storage, &root).await;
        }
        Ok(())
    }
}

fn launcher() -> Result<Launcher> {
    let executable = env::current_exe().context(NO_EXECUTABLE)?;
    Ok(Launcher::new(executable, env::vars_os()))
}

fn reached(target: &Target, connected: Result<RemoteHost, ApiError>) -> Result<RemoteHost> {
    connected.map_err(|e| Report::new(e).wrap_err(format!("{UNREACHABLE} {target}")))
}

/// `maki attach --stdio`, the bridge `--remote` runs there, which prints nothing but the
/// wire. If it `asks`, it starts nothing while the folder waits for a trust answer, and
/// only says so by its exit code: it has no terminal to ask on. A host of another wire
/// without work is replaced, but not on a `redial`.
pub async fn bridge(folder: &Path, asks: bool, redial: bool, no_jit: bool) -> Result<()> {
    let launcher = launcher()?;
    // In full ahead of any error, since the client may not know the home here.
    let folder = canonical(&path::absolute(folder)?).context(NO_FOLDER)?;
    let storage = setup::state_dir()?;
    if asks {
        let policy = serve::client_settings(no_jit).await?.trust;
        if project_trust::has_open_question(&storage, &folder, &policy) {
            crate::exit(OPEN_QUESTION_EXIT_CODE).await;
        }
    }
    let place = Place::of(&storage, &folder)?;
    let _agent = launcher.lend_agent(&place);
    let host = launcher.reach(&place, &folder, !redial).await?;
    let mut output = stdout();
    // For a listener, which has no other way to know. A client that is gone ends the bridge.
    let _ = output.write_all(&[knock::REACHED]).await;
    let _ = output.flush().await;
    daemon::carry((stdin(), output), host.into_split()).await;
    Ok(())
}

/// `maki acp --attach`: the editor's sessions run in the host of their folder, so they
/// outlive the editor.
pub async fn acp(cli: Cli) -> Result<()> {
    // Taken before any `.env` loads, as for `maki acp` without a host.
    let child_env = env::vars_os().collect();
    let client = Client::load(cli.no_jit).await?;
    let here = canonical(&env::current_dir().context(CWD_GONE)?)?;
    client.log_to(&here);
    let interrupt = Interrupt::install();
    let storage = setup::state_dir()?;
    maki_acp::attach(AttachParams {
        dialer: client.local_dialer(&storage, here.clone())?,
        launch_dir: here,
        child_env,
        relay: env::var_os(RELAYED_ENV).is_none(),
        background: cli.background_wait().is_some(),
        stop: interrupt.stop(),
    })
    .await?;
    interrupt.exit_if_caught().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MISSING: &str = "no/such/folder";

    #[tokio::test]
    async fn a_folder_that_is_missing_there_is_named_in_full() {
        let missing = env::current_dir().unwrap().join(MISSING);

        let failed = bridge(Path::new(MISSING), false, false, true).await;

        let failed = format!("{:#}", failed.unwrap_err());
        assert!(failed.contains(NO_FOLDER), "{failed}");
        assert!(failed.contains(&*missing.to_string_lossy()), "{failed}");
    }
}
