//! The terminals of the clients: a shell or the login of maki on a pty, in the folder of the
//! session. It ends with its shell, and with its client, the session or the host, whichever
//! comes first.

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use maki_agent::CancelTrigger;
use maki_protocol::SubscriptionId;
use tokio::sync::Semaphore;
use tokio::time::timeout;

const MAX_OPEN: u32 = 64;
/// Longer than a hangup with its kill takes. Not even a kill ends a process that waits for a dead
/// disk.
const END_LIMIT: Duration = Duration::from_secs(3);
const SHELL_VAR: &str = "SHELL";
/// As a login without a shell of its own gets it.
const FALLBACK_SHELL: &str = "/bin/sh";

/// All that ever runs in a terminal. A client only picks one of them.
#[derive(Debug, Clone)]
pub struct TerminalPrograms {
    pub shell: PathBuf,
    /// The maki that signs in. By its path, as the `PATH` may have another one.
    pub maki: PathBuf,
}

impl TerminalPrograms {
    /// Asked at the start, since an update puts another file in the place of this maki.
    pub fn of_this_process() -> Option<Self> {
        let shell = env::var_os(SHELL_VAR).filter(|shell| !shell.is_empty());
        Some(Self {
            shell: shell.map_or_else(|| FALLBACK_SHELL.into(), PathBuf::from),
            maki: env::current_exe().ok()?,
        })
    }
}

pub(super) struct Terminals {
    /// Dropping one hangs the terminal of that client up. It stays here after its shell.
    open: Mutex<HashMap<SubscriptionId, CancelTrigger>>,
    /// Each holds a place until it was hung up and its shell is gone.
    places: Arc<Semaphore>,
}

impl Default for Terminals {
    fn default() -> Self {
        Self {
            open: Mutex::default(),
            places: Arc::new(Semaphore::new(MAX_OPEN as usize)),
        }
    }
}

impl Terminals {
    fn open(&self) -> MutexGuard<'_, HashMap<SubscriptionId, CancelTrigger>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn hang_up(&self, client: &SubscriptionId) {
        self.open().remove(client);
    }

    pub(super) fn is_any_open(&self) -> bool {
        self.places.available_permits() < MAX_OPEN as usize
    }

    /// Hangs all up, and waits until each is, up to [`END_LIMIT`].
    pub(super) async fn end(&self) {
        self.open().clear();
        let _ = timeout(END_LIMIT, self.places.acquire_many(MAX_OPEN)).await;
    }
}

#[cfg(unix)]
mod pty {
    use std::io;
    use std::os::fd::OwnedFd;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::Path;
    use std::process::Command;
    use std::sync::{Arc, Weak};
    use std::time::Duration;

    use futures::future::join_all;
    use maki_agent::{CancelToken, ChildGuard};
    use maki_protocol::{
        ApiError, Bytes, Command as HostCommand, CommandKey, ConfigChange, OpenTerminal,
        RejectCode, SubscriptionId, Terminal, TerminalEnd, TerminalInput, TerminalOutput,
        TerminalProgram, TerminalSize, feature,
    };
    use maki_providers::strip_provider_keys;
    use rustix::fs::{Mode, OFlags, open as open_file};
    use rustix::io::{FdFlags, fcntl_setfd, ioctl_fionbio, read, write};
    use rustix::process::{
        Pid, Signal, ioctl_tiocsctty, kill_process_group, setsid, test_kill_process_group,
    };
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::stdio::stdin;
    use rustix::termios::{Winsize, tcgetpgrp, tcsetwinsize};
    use tokio::io::unix::AsyncFd;
    use tokio::process::Command as ProcessCommand;
    use tokio::sync::OwnedSemaphorePermit;
    use tokio::sync::mpsc::{Receiver, Sender};
    use tokio::time::{sleep, timeout};
    use tracing::warn;

    use super::TerminalPrograms;
    use crate::host::driver::Driver;
    use crate::host::{
        Hosted, Hosting, LocalHost, Registry, Request, blocking, internal, mint, not_subscribed,
        post, rejected, resolve_model, unsupported,
    };

    const LOGIN_SHELL: &[&str] = &["-l"];
    const LOGIN: &[&str] = &["auth", "login"];
    const TERM_VAR: &str = "TERM";
    const TOO_MANY: &str = "too many terminals are open on this host";
    /// What a pty hands out at once.
    const PIECE: usize = 4096;
    /// How long the output may pause after the shell is gone. Only a job that it left behind
    /// makes this count, as the terminal ends with the last process else.
    const LAST_WORDS: Duration = Duration::from_millis(200);
    /// Such a job may also print for ever. This is more than a pty holds back.
    const LAST_PIECES: usize = 32;
    /// For an editor to save its swap file.
    const HANGUP_GRACE: Duration = Duration::from_secs(1);
    const HANGUP_POLL: Duration = Duration::from_millis(20);
    /// For the sessions to hear of a login, which its user waits for.
    const LOGIN_LIMIT: Duration = Duration::from_secs(5);
    /// What a shell adds to the number of a signal.
    const SIGNAL_BASE: i32 = 128;

    impl Registry {
        /// The client has a terminal from now on, and the last one it had is hung up. Under the
        /// lock of its subscription, so none opens behind the end of that.
        fn admit(
            &self,
            client: &SubscriptionId,
        ) -> Result<(CancelToken, OwnedSemaphorePermit), ApiError> {
            let subscriptions = self.subscriptions();
            if !subscriptions.contains_key(client) {
                return Err(not_subscribed(client));
            }
            let place = Arc::clone(&self.terminals.places).try_acquire_owned();
            let place = place.map_err(|_| rejected(RejectCode::InvalidValue, TOO_MANY))?;
            let (trigger, hung_up) = CancelToken::new();
            self.terminals.open().insert(client.clone(), trigger);
            Ok((hung_up, place))
        }
    }

    impl LocalHost {
        /// With the rights of a `!` command: the same user, folder and env.
        pub(in crate::host) async fn open_terminal(
            &self,
            client: &SubscriptionId,
            open: OpenTerminal,
        ) -> Result<Terminal, ApiError> {
            let programs = self.params.terminals.clone();
            let programs = programs.ok_or_else(|| unsupported(feature::TERMINAL))?;
            // A host that leaves lets none in, as with a command.
            let on_its_way = self.commands.acquire().await;
            let session = self.subscription(client)?;
            let hosted = self.hosted(&session).await?;
            let folder = hosted.look(&session, Driver::folder).await?;
            let (hung_up, place) = self.registry.admit(client)?;
            // Its place has the host stay from here on.
            drop(on_its_way);
            let signs_in = open.program == TerminalProgram::Login;
            let host = signs_in.then(|| Arc::downgrade(&self.0));
            let starting = started(&hung_up, move || start(&programs, &open, &folder));
            let (pty, child) = starting.await?;
            // SAFETY: an `OwnedFd` is open and the same one for as long as it lives.
            let pty = unsafe { AsyncFd::register(pty) }.map_err(|e| internal(&e))?;
            let (terminal, end) = Terminal::pair();
            tokio::spawn(async move {
                serve(pty, child, end, hung_up, host).await;
                drop(place);
            });
            Ok(terminal)
        }

        /// Somebody signed in here. Each session connects to its model again at its next run, or
        /// to the one the host found only now. One that hangs holds up no other, and the user
        /// only for a moment.
        pub(super) async fn signed_in(&self) {
            self.params.models.look_again();
            let sessions = self.registry.sessions().clone();
            let connecting = sessions.values().map(|hosted| async move {
                if let Err(error) = self.connect_again(hosted).await {
                    warn!(session = %hosted.name, %error, "a login did not reach a session");
                }
            });
            if timeout(LOGIN_LIMIT, join_all(connecting)).await.is_err() {
                warn!(limit = ?LOGIN_LIMIT, "a login did not reach every session in time");
            }
        }

        async fn connect_again(&self, hosted: &Hosted) -> Result<(), ApiError> {
            let model = |driver: &Driver| Some(driver.view().config.as_ref()?.model.clone());
            let name = &hosted.name;
            let Some(had) = hosted.look(name, model).await? else {
                return Ok(());
            };
            let spec = self.params.factory.after_login(had.clone()).await;
            let resolved = resolve_model(&spec, &hosted.model_policy).await?;
            // No other command gets between this look and the change, so a model that somebody
            // picked meanwhile stays. The session connects to that one anyway.
            let _in_order = hosted.sends.lock().await;
            if hosted.look(name, model).await? != Some(had) {
                return Ok(());
            }
            // Nobody waits for the ack, as every later prompt is behind it.
            let sent = post(&hosted.requests, name, |reply| Request::Command {
                by: SubscriptionId::plugins(),
                key: CommandKey(mint()),
                command: HostCommand::Config {
                    change: ConfigChange::Model { model: spec },
                },
                model: Some(Box::new(resolved)),
                path: None,
                reply,
            });
            sent.map(drop)
        }
    }

    /// What `start` made, unless the client is gone first. A profile or a folder can lie on a disk
    /// that never answers. What starts after all is killed, as its guard is dropped.
    pub(super) async fn started<T: Send + 'static>(
        hung_up: &CancelToken,
        start: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> Result<T, ApiError> {
        tokio::select! {
            started = blocking(start) => started?.map_err(|e| internal(&e)),
            () = hung_up.cancelled() => Err(Terminal::hung_up()),
        }
    }

    fn winsize(TerminalSize { rows, columns }: &TerminalSize) -> Winsize {
        Winsize {
            ws_row: *rows,
            ws_col: *columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }

    /// The child leads a session of its own, whose terminal is the pty. This process keeps
    /// nothing of its side, so the output ends with the last process there.
    fn start(
        programs: &TerminalPrograms,
        open: &OpenTerminal,
        folder: &Path,
    ) -> io::Result<(OwnedFd, ChildGuard)> {
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;
        // Or a tool that another thread starts right now would have the terminal too. macOS has
        // no such flag and our spawns share no lock, so there that moment remains.
        #[cfg(target_os = "linux")]
        let flags = flags | OpenptFlags::CLOEXEC;
        let pty = openpt(flags)?;
        fcntl_setfd(&pty, FdFlags::CLOEXEC)?;
        grantpt(&pty)?;
        unlockpt(&pty)?;
        let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
        let end = open_file(ptsname(&pty, Vec::new())?, flags, Mode::empty())?;
        tcsetwinsize(&end, winsize(&open.size))?;
        ioctl_fionbio(&pty, true)?;

        let (program, args) = match open.program {
            TerminalProgram::Shell => (&programs.shell, LOGIN_SHELL),
            TerminalProgram::Login => (&programs.maki, LOGIN),
        };
        let mut command = Command::new(program);
        strip_provider_keys(&mut command)
            .args(args)
            .env(TERM_VAR, &open.term)
            .current_dir(folder)
            .stdin(end.try_clone()?)
            .stdout(end.try_clone()?)
            .stderr(end);
        // SAFETY: both are one system call each, which is sound between fork and exec.
        unsafe {
            command.pre_exec(|| {
                setsid()?;
                ioctl_tiocsctty(stdin())?;
                Ok(())
            });
        }
        let child = ProcessCommand::from(command).spawn()?;
        Ok((pty, ChildGuard::new(child)))
    }

    /// Nothing in here waits for the other way, or a shell that prints while the user pastes
    /// would hang.
    async fn serve(
        pty: AsyncFd<OwnedFd>,
        mut child: ChildGuard,
        end: TerminalEnd,
        hung_up: CancelToken,
        host: Option<Weak<Hosting>>,
    ) {
        let TerminalEnd { mut input, output } = end;
        let code = tokio::select! {
            code = print(&pty, &mut child, &output) => code,
            () = type_in(&pty, &mut input) => None,
            // The input can wait for a shell that reads nothing.
            () = output.closed() => None,
            () = hung_up.cancelled() => None,
        };
        let Some(code) = code else {
            return hang_up(pty.get_ref(), &mut child).await;
        };
        let tell = async {
            if code == 0
                && let Some(host) = host.and_then(|host| host.upgrade())
            {
                LocalHost(host).signed_in().await;
            }
            let _ = output.send(TerminalOutput::Ended(Ok(code))).await;
        };
        let _ = hung_up.race(tell).await;
    }

    /// Until the shell is gone, whose exit code it returns. Reads only what there is a place for,
    /// so a client that does not read stops the shell. `None` if there is no client.
    async fn print(
        pty: &AsyncFd<OwnedFd>,
        child: &mut ChildGuard,
        output: &Sender<TerminalOutput>,
    ) -> Option<i32> {
        let status = loop {
            let place = output.reserve().await.ok()?;
            tokio::select! {
                // First, or a job that prints for ever would outlive it on the screen.
                biased;
                status = child.status() => break status,
                piece = read_piece(pty) => match piece {
                    Some(piece) => place.send(TerminalOutput::Printed(piece)),
                    // It closed its terminal and runs on.
                    None => break child.status().await,
                },
            }
        };
        for _ in 0..LAST_PIECES {
            let Ok(Some(piece)) = timeout(LAST_WORDS, read_piece(pty)).await else {
                break;
            };
            output.send(TerminalOutput::Printed(piece)).await.ok()?;
        }
        let status = status.ok()?;
        let signal = || SIGNAL_BASE + status.signal().unwrap_or_default();
        Some(status.code().unwrap_or_else(signal))
    }

    /// `None` once no process has the terminal any more.
    async fn read_piece(pty: &AsyncFd<OwnedFd>) -> Option<Bytes> {
        let mut piece = vec![0; PIECE];
        loop {
            let mut ready = pty.readable().await.ok()?;
            let read = ready.try_io(|pty| Ok(read(pty.get_ref(), &mut piece[..])?));
            match read {
                Ok(Ok(len @ 1..)) => {
                    piece.truncate(len);
                    return Some(Bytes(piece));
                }
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Ok(_) => return None,
                // It was not ready after all.
                Err(_) => {}
            }
        }
    }

    /// Until the client lets go of its side.
    async fn type_in(pty: &AsyncFd<OwnedFd>, input: &mut Receiver<TerminalInput>) {
        while let Some(input) = input.recv().await {
            let taken = match input {
                TerminalInput::Keys { keys } => write_all(pty, &keys.0).await,
                TerminalInput::Size { size } => {
                    tcsetwinsize(pty.get_ref(), winsize(&size)).map_err(io::Error::from)
                }
            };
            // One that is on its way out says so by its exit.
            if let Err(error) = taken {
                warn!(%error, "a terminal did not take its input");
            }
        }
    }

    async fn write_all(pty: &AsyncFd<OwnedFd>, mut keys: &[u8]) -> io::Result<()> {
        while !keys.is_empty() {
            let mut ready = pty.writable().await?;
            if let Ok(written) = ready.try_io(|pty| Ok(write(pty.get_ref(), keys)?)) {
                keys = &keys[written?..];
            }
        }
        Ok(())
    }

    /// As when a real terminal closes. A shell passes that on to its jobs. The shell and the job in
    /// front, which has a group of its own, are killed if they are still there after a moment.
    /// A job in the background that takes no hangup runs on, as `nohup` promises.
    async fn hang_up(pty: &OwnedFd, child: &mut ChildGuard) {
        let shell = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
        let front = tcgetpgrp(pty).ok().filter(|front| Some(*front) != shell);
        let groups: Vec<Pid> = shell.into_iter().chain(front).collect();
        for group in &groups {
            let _ = kill_process_group(*group, Signal::HUP);
        }
        let gone = async {
            let _ = child.status().await;
            while groups
                .iter()
                .any(|group| test_kill_process_group(*group).is_ok())
            {
                sleep(HANGUP_POLL).await;
            }
        };
        if timeout(HANGUP_GRACE, gone).await.is_err() {
            for group in groups {
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
        child.kill_and_reap().await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{OnceLock, Weak, mpsc};

    use async_trait::async_trait;
    use futures::future::pending;
    use maki_agent::CancelToken;
    use maki_agent::headless::{Connector, SessionSetup};
    use maki_config::ModelPolicy;
    use maki_protocol::{
        ApiError, AskKinds, BackgroundMode, Bytes, ClientInfo, ClientKind, Command, CommandKey,
        ConfigChange, ExcludedTools, OpenSession, OpenTerminal, Policy, PromptInput, QuestionMode,
        RunOutcome, SessionApi, SessionId, StartConfig, Subscriber, Terminal, TerminalInput,
        TerminalOutput, TerminalProgram, TerminalSize, feature,
    };
    use maki_storage::StateDir;
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::pause;

    use super::*;
    use crate::host::driver::Driver;
    use crate::host::{
        HostParams, Hosting, LocalHost, SessionFactory, SetupRequest, mint, unsupported,
    };
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch};

    const CLIENT: &str = "terminal-tests";
    const TERM: &str = "xterm-of-the-client";
    const REPLY: &str = "done";
    const PROMPT: &str = "go";
    const FOUND: &str = "anthropic/claude-sonnet-4-5";
    const PICKED: &str = "anthropic/claude-sonnet-4-20250514";
    const SIGNED_IN: &str = "signed-in";
    const EXECUTABLE: u32 = 0o755;
    const ENTER: &str = "\n";
    /// Names itself, and dies of nothing but a kill.
    const STUBBORN: &str = "trap '' HUP\necho \"pid $$.\"\nwhile :; do sleep 1000; done";
    const HANG_GUARD: Duration = Duration::from_secs(30);
    const HUNG: &str = "what the test waited for never came";
    const OUTLIVED: &str = "the shell outlived what it belongs to";
    const NO_PID: &str = "the shell did not name its process";
    const TAKEN: &str = "a host without terminals opened one";
    const SET_TWICE: &str = "one thing happens during a login";

    /// What happens while the host looks for the model of a login.
    enum During {
        /// It never finds any.
        Hangs,
        /// The user picks another one.
        Picks(Weak<Hosting>, SubscriptionId),
    }

    /// Finds a model once the login left its mark.
    struct SignsIn {
        stack: ScriptedStack,
        folder: PathBuf,
        during: OnceLock<During>,
    }

    #[async_trait]
    impl SessionFactory for SignsIn {
        async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
            self.stack.setup(request).await
        }

        fn model_policy(&self) -> Arc<ModelPolicy> {
            self.stack.model_policy()
        }

        fn connector(&self) -> Option<Arc<dyn Connector>> {
            self.stack.connector()
        }

        async fn after_login(&self, model: String) -> String {
            match self.during.get() {
                Some(During::Hangs) => pending::<()>().await,
                Some(During::Picks(host, client)) => {
                    let host = LocalHost(host.upgrade().expect(HUNG));
                    let change = ConfigChange::Model {
                        model: PICKED.into(),
                    };
                    let pick = Command::Config { change };
                    host.send(client, CommandKey(mint()), pick).await.unwrap();
                }
                None => {}
            }
            match self.folder.join(SIGNED_IN).exists() {
                true => FOUND.into(),
                false => model,
            }
        }
    }

    struct Rig {
        host: LocalHost,
        factory: Arc<SignsIn>,
        session: SessionId,
        watch: Watch,
        cwd: TempDir,
        _state: TempDir,
    }

    /// A program that does `script` whatever it is called with, like the `-l` of a shell.
    fn program(dir: &TempDir, script: &str) -> PathBuf {
        let path = dir.path().join(CLIENT);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(EXECUTABLE)).unwrap();
        path
    }

    impl Rig {
        /// Both programs do `script`.
        async fn new(script: &str) -> Self {
            let state = TempDir::new().unwrap();
            let program = program(&state, script);
            let programs = TerminalPrograms {
                shell: program.clone(),
                maki: program,
            };
            Self::with(Some(programs), state).await
        }

        async fn with(terminals: Option<TerminalPrograms>, state: TempDir) -> Self {
            let cwd = TempDir::new().unwrap();
            let storage = StateDir::from_path(state.path().to_path_buf());
            let factory = Arc::new(SignsIn {
                stack: ScriptedStack::new(ScriptedProvider::new(vec![Turn::Text(REPLY)])),
                folder: cwd.path().to_path_buf(),
                during: OnceLock::new(),
            });
            let host = LocalHost::new(HostParams {
                terminals,
                ..HostParams::new(factory.clone(), storage)
            });
            let open = OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
                policy: Policy {
                    background: BackgroundMode::Wake,
                    questions: QuestionMode::Excluded,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = host.open(open).await.unwrap().id;
            let watch = attach(&host, &session).await;
            Self {
                host,
                factory,
                session,
                watch,
                cwd,
                _state: state,
            }
        }

        async fn open(&self, program: TerminalProgram) -> Result<Terminal, ApiError> {
            let open = OpenTerminal {
                program,
                term: TERM.into(),
                size: size(24, 80),
            };
            self.host.terminal(&self.watch.id, open).await
        }

        fn during_a_login(&self, during: During) {
            assert!(self.factory.during.set(during).is_ok(), "{SET_TWICE}");
        }

        async fn shell(&self) -> Terminal {
            self.open(TerminalProgram::Shell).await.unwrap()
        }

        /// Until no process of a terminal is left.
        async fn is_rid_of_all(&self) {
            let places = self.host.registry.terminals.places.acquire_many(MAX_OPEN);
            drop(timeout(HANG_GUARD, places).await.expect(OUTLIVED));
        }
    }

    async fn attach(host: &LocalHost, session: &SessionId) -> Watch {
        let subscriber = Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        Watch::attach(host, session, subscriber).await
    }

    fn size(rows: u16, columns: u16) -> TerminalSize {
        TerminalSize { rows, columns }
    }

    async fn types(terminal: &Terminal, keys: &str) {
        let keys = Bytes(keys.into());
        let typed = terminal.input.send(TerminalInput::Keys { keys });
        typed.await.expect(HUNG);
    }

    /// Reads on until `said` has `text`.
    async fn until(terminal: &mut Terminal, said: &mut String, text: &str) {
        let reading = async {
            while !said.contains(text) {
                match terminal.output.recv().await {
                    Some(TerminalOutput::Printed(Bytes(bytes))) => {
                        said.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    end => panic!("{end:?} ahead of {text}: {said}"),
                }
            }
        };
        timeout(HANG_GUARD, reading).await.expect(HUNG);
    }

    /// All that it still says, and its end.
    async fn rest(terminal: &mut Terminal) -> (String, Option<Result<i32, ApiError>>) {
        let mut said = Vec::new();
        let reading = async {
            loop {
                match terminal.output.recv().await {
                    Some(TerminalOutput::Printed(Bytes(bytes))) => said.extend(bytes),
                    Some(TerminalOutput::Ended(ended)) => return Some(ended),
                    None => return None,
                }
            }
        };
        let ended = timeout(HANG_GUARD, reading).await.expect(HUNG);
        (String::from_utf8_lossy(&said).into_owned(), ended)
    }

    async fn stubborn(terminal: &mut Terminal) -> Pid {
        let mut said = String::new();
        until(terminal, &mut said, ".").await;
        let pid = said
            .split(['.', ' '])
            .nth(1)
            .and_then(|pid| pid.parse().ok());
        pid.and_then(Pid::from_raw).expect(NO_PID)
    }

    #[tokio::test]
    async fn a_terminal_runs_a_shell_in_the_folder_of_the_session() {
        let rig = Rig::new("pwd -P\nread line\necho \"$line on $TERM\"\nexit 3").await;
        let mut terminal = rig.shell().await;
        types(&terminal, "typed\n").await;

        let (said, ended) = rest(&mut terminal).await;

        let folder = rig.cwd.path().canonicalize().unwrap();
        assert!(said.contains(&*folder.to_string_lossy()), "{said}");
        assert!(said.contains(&format!("typed on {TERM}")), "{said}");
        assert_eq!(ended, Some(Ok(3)));
        rig.is_rid_of_all().await;
    }

    #[tokio::test]
    async fn a_new_size_reaches_the_shell() {
        let rig = Rig::new("while read -r _; do stty size; done").await;
        let mut terminal = rig.shell().await;
        let mut said = String::new();
        types(&terminal, ENTER).await;
        until(&mut terminal, &mut said, "24 80").await;

        let resized = TerminalInput::Size {
            size: size(50, 132),
        };
        terminal.input.send(resized).await.expect(HUNG);
        types(&terminal, ENTER).await;

        until(&mut terminal, &mut said, "50 132").await;
    }

    #[derive(Clone, Copy)]
    enum Goes {
        Terminal,
        Subscription,
        Session,
        Host,
        /// The same client opens the next one.
        Next,
    }

    /// It ignores the hangup, so each way has to end in a kill.
    #[test_case(Goes::Terminal ; "without_a_word")]
    #[test_case(Goes::Subscription ; "with_its_subscription")]
    #[test_case(Goes::Session ; "with_the_session")]
    #[test_case(Goes::Host ; "with_the_host")]
    #[test_case(Goes::Next ; "for_the_next_terminal")]
    #[tokio::test]
    async fn a_client_that_goes_takes_its_terminal_along(goes: Goes) {
        let rig = Rig::new(STUBBORN).await;
        let mut terminal = rig.shell().await;
        let shell = stubborn(&mut terminal).await;
        assert!(rig.host.is_busy().await);

        match goes {
            Goes::Terminal => drop(terminal),
            Goes::Subscription => rig.host.detach(&rig.watch.id).await.unwrap(),
            Goes::Session => {
                rig.host.close(rig.session.clone()).await.unwrap();
            }
            Goes::Host => {
                rig.host.end().await;
                assert_eq!(test_kill_process(shell), Err(Errno::SRCH), "{OUTLIVED}");
            }
            Goes::Next => {
                let _next = rig.shell().await;
                assert_eq!(rest(&mut terminal).await.1, None);
            }
        }

        rig.is_rid_of_all().await;
        assert_eq!(test_kill_process(shell), Err(Errno::SRCH), "{OUTLIVED}");
    }

    /// It has the terminal open still, as it takes no hangup, and may print for ever.
    #[test_case("trap '' HUP\nsleep 100 &" ; "quiet")]
    #[test_case("trap '' HUP\nyes &" ; "loud")]
    #[tokio::test]
    async fn a_job_in_the_background_does_not_keep_the_terminal(script: &str) {
        let rig = Rig::new(script).await;
        let mut terminal = rig.shell().await;
        assert_eq!(rest(&mut terminal).await.1, Some(Ok(0)));
    }

    /// What he typed still waits for the shell as he goes.
    #[test_case("yes" ; "loud")]
    #[test_case("sleep 1000" ; "silent")]
    #[tokio::test]
    async fn a_shell_that_reads_nothing_goes_with_its_client(runs: &str) {
        let rig = Rig::new(&format!("stty raw -echo\nprintf ready\nexec {runs}")).await;
        let mut terminal = rig.shell().await;
        until(&mut terminal, &mut String::new(), "ready").await;
        let keys = Bytes(vec![b'x'; 64 * 1024]);
        for _ in 0..4 {
            let keys = keys.clone();
            let typed = terminal.input.send(TerminalInput::Keys { keys });
            typed.await.expect(HUNG);
        }

        drop(terminal);

        rig.is_rid_of_all().await;
    }

    /// Nothing else would ever end the wait for a disk that is gone.
    #[tokio::test]
    async fn a_terminal_that_never_starts_is_hung_up() {
        let (trigger, hung_up) = CancelToken::new();
        let (_answer, dead_disk) = mpsc::channel::<()>();
        drop(trigger);
        let starting = pty::started(&hung_up, move || Ok(dead_disk.recv().is_ok()));
        let started = timeout(HANG_GUARD, starting).await.expect(HUNG);
        assert_eq!(started, Err(Terminal::hung_up()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_process_that_nothing_ends_does_not_keep_the_host() {
        let terminals = Terminals::default();
        let _stuck = terminals.places.try_acquire().unwrap();
        timeout(HANG_GUARD, terminals.end()).await.expect(HUNG);
    }

    #[tokio::test]
    async fn a_host_of_no_tui_opens_no_terminal() {
        let rig = Rig::with(None, TempDir::new().unwrap()).await;
        let refused = rig.open(TerminalProgram::Shell).await.err();
        assert_eq!(refused, Some(unsupported(feature::TERMINAL)), "{TAKEN}");
    }

    /// Before the client hears of the end, so it can send its prompt right away.
    #[tokio::test]
    async fn a_login_there_gives_the_session_a_model() {
        let script = format!("[ \"$*\" = 'auth login' ] && : > {SIGNED_IN}");
        let mut rig = Rig::new(&script).await;
        let mut terminal = rig.open(TerminalProgram::Login).await.unwrap();
        assert_eq!(rest(&mut terminal).await.1, Some(Ok(0)));

        let prompt = Command::Prompt {
            input: PromptInput {
                text: PROMPT.into(),
                images: Vec::new(),
            },
        };
        let sent = rig.host.send(&rig.watch.id, CommandKey(mint()), prompt);
        sent.await.unwrap();

        let (outcome, _) = timeout(HANG_GUARD, rig.watch.run_ended())
            .await
            .expect(HUNG);
        assert!(matches!(outcome, RunOutcome::Done { .. }), "{outcome:?}");
        let config = rig.watch.view.config.as_ref();
        assert_eq!(config.map(|config| &*config.model), Some(FOUND));
    }

    #[tokio::test]
    async fn a_login_undoes_no_switch_made_meanwhile() {
        let rig = Rig::new("exit 0").await;
        let host = Arc::downgrade(&rig.host.0);
        rig.during_a_login(During::Picks(host, rig.watch.id.clone()));

        let mut terminal = rig.open(TerminalProgram::Login).await.unwrap();
        assert_eq!(rest(&mut terminal).await.1, Some(Ok(0)));

        let hosted = rig.host.hosted(&rig.session).await.unwrap();
        let model = |driver: &Driver| Some(driver.view().config.as_ref()?.model.clone());
        let model = hosted.look(&rig.session, model).await.unwrap();
        assert_eq!(model.as_deref(), Some(PICKED));
    }

    #[tokio::test]
    async fn a_session_that_hangs_does_not_keep_the_user_after_a_login() {
        let rig = Rig::new("exit 0").await;
        rig.during_a_login(During::Hangs);
        pause();
        let told = timeout(HANG_GUARD, rig.host.signed_in());
        told.await.expect(HUNG);
    }
}
