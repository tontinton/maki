//! `maki serve --listen`: lets other machines reach the hosts of this one on a port. What a client
//! has to know for that is in one file, which `maki serve secret` shows.
//!
//! Anybody can connect. So until a connection has shown the token ([`Door::let_in`]) it gets
//! little time and little memory, no process, and no word of it into a log. After that it is the
//! user, and gets a `maki attach --stdio` of its own. The listener only carries bytes for it, so
//! it knows no wire and outlives updates.

use std::collections::VecDeque;
use std::env;
use std::io::{self, IsTerminal as _};
use std::mem;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use color_eyre::Result;
use color_eyre::eyre::{Context, bail, eyre};
use maki_acp::router::quoted;
use maki_protocol::plain_text;
use maki_storage::auth::{ListenAuth, listen_auth_path, load_listen_auth, save_listen_auth};
use maki_storage::{StateDir, eprintln, paths, println};
use rcgen::CertifiedKey;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, copy, split};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant, interval, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tracing::{debug, info, warn};

use super::knock::{
    ALPN, Answer, HELLO_MAX, Hello, KNOCK_LIMIT, REACHED, Refusal, Secret, Sha256Sum, Token,
    encode, keep_alive, listener_tls, read_line, sum, write_line,
};
use super::serve;
use crate::interrupt::Interrupt;
use crate::remote::{Address, Machine, Target};
use crate::setup;

pub const NO_ADDRESS: &str = "\
    --listen needs an address. One of this machine, so only its network can knock:\n  \
    maki serve --listen 100.64.0.5\n\
    Or every network of this machine:\n  \
    maki serve --listen 0.0.0.0";
/// How many may knock at once. One more takes the place of the oldest, so who holds them all
/// has to be faster than a handshake to keep others out.
const KNOCKS_MAX: usize = 16;
/// How soon a new secret counts, and who came in with the old one is out.
const LOOK_INTERVAL: Duration = Duration::from_secs(2);
/// Without file descriptors `accept` fails again at once.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// For the last word of the host once the client is done.
const PARTING_LIMIT: Duration = Duration::from_secs(10);
/// For the last lines of a bridge that ended, in case something it left behind holds its stderr
/// open.
const WORDS_LIMIT: Duration = Duration::from_secs(1);
/// Of those, what goes to the client. It fits an [`Answer`] however it is escaped.
const WORDS_MAX: usize = 16 * 1024;
const READ_SIZE: usize = 1024;
const BRIDGE_ARGS: [&str; 2] = ["attach", "--stdio"];
const REDIAL: &str = "--redial";
/// No folder reads as an option.
const END_OF_OPTIONS: &str = "--";
/// The port lends no host the ssh agent of the listener.
const AGENT_VAR: &str = "SSH_AUTH_SOCK";
/// Stands for the address when it is every one.
const ANY_ADDRESS: &str = "ADDRESS";
/// Nobody reads it. A client knows the certificate by its fingerprint.
const CERTIFICATE_NAME: &str = "maki";

const NO_HANDSHAKE: &str = "no handshake";
const NO_ALPN: &str = "speaks another protocol";
const NO_HELLO: &str = "no first line";
const WRONG_TOKEN: &str = "wrong secret";
const LATE: &str = "took too long";
const PUSHED_OUT: &str = "too many knocked after it";

const NO_AUTH: &str =
    "read the secret of this machine. To make a new one: `maki serve secret --new`";
const BROKEN_AUTH: &str = "the file with the secret is broken";
const NOT_SAVED: &str = "save the new secret";
const NO_KEY: &str = "make a key";
const NO_RANDOM: &str = "the system gives no random bytes";
const OLD_IS_VOID: &str = "The old secret lets nobody in any more, and who came in with it is out.";
const HOSTS_GO_ON: &str = "Hosts and what runs in them go on. `maki serve stop` ends them.";
const NO_STATE_DIR: &str = "resolve state directory";
const NO_EXECUTABLE: &str = "find the maki executable";
const NO_HOME: &str = "this user has no home directory";
const CWD_GONE: &str = "read the current directory";
const NOT_BOUND: &str = "listen on";
const NO_BRIDGE: &str = "maki did not start there";
const NO_WORDS: &str = "maki ended there and did not say why";

/// `maki serve --listen`, until a signal ends it. The hosts go on.
pub async fn run(address: SocketAddr, no_jit: bool) -> Result<()> {
    let here = env::current_dir().context(CWD_GONE)?;
    let state = StateDir::resolve().context(NO_STATE_DIR)?;
    let Some(home) = paths::home() else {
        bail!(NO_HOME);
    };
    // Now, as an update takes the name away from the file that runs.
    let executable = env::current_exe().context(NO_EXECUTABLE)?;
    let settings = serve::client_settings(no_jit).await?;
    let mut port = Port::new(state, Bridge { executable, home })?;
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("{NOT_BOUND} {address}"))?;
    let address = listener.local_addr()?;
    setup::init_logging(&settings.storage, &here);
    setup::install_panic_log_hook();
    let interrupt = Interrupt::install();
    let stop = interrupt.stop();
    let file = port.file();
    info!(%address, file = %file.display(), "listening");
    port.invite(address, &here)?;
    let mut look = interval(LOOK_INTERVAL);
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            _ = look.tick() => {
                let KeptOut { all, wrong_secret } = port.kept_out();
                if all > 0 {
                    info!(all, wrong_secret, "kept out");
                }
                if port.look()? {
                    info!("another secret, everybody is out");
                    println!("{OLD_IS_VOID} {HOSTS_GO_ON}");
                    port.invite(address, &here)?;
                }
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => match keep_alive(&stream) {
                    Ok(()) => port.knock(stream, peer),
                    Err(error) => debug!(%peer, %error, "gone at once"),
                },
                Err(error) => {
                    warn!(%error, "cannot accept a connection");
                    sleep(ACCEPT_PAUSE).await;
                }
            },
        }
    }
    drop(port);
    interrupt.exit_if_caught().await;
    Ok(())
}

/// How many knocks came to nothing. The log gets this and not each of them, or a stranger could
/// push everything else out of it.
#[derive(Debug, Default, PartialEq, Eq)]
struct KeptOut {
    all: u64,
    wrong_secret: u64,
}

/// Who may come in, and who is in. Dropping it ends every connection.
struct Port {
    state: StateDir,
    auth: ListenAuth,
    door: Arc<Door>,
    /// The places of those who knock, the oldest first. Dropping one ends its knock. Each is
    /// closed once its knock is over.
    places: VecDeque<oneshot::Sender<()>>,
    /// The error is why one was kept out.
    connections: JoinSet<Result<(), &'static str>>,
    kept_out: KeptOut,
}

impl Port {
    fn new(state: StateDir, bridge: Bridge) -> Result<Self> {
        let auth = current_auth(&state)?;
        Ok(Self {
            state,
            door: Arc::new(Door::new(&auth, bridge)?),
            auth,
            places: VecDeque::new(),
            connections: JoinSet::new(),
            kept_out: KeptOut::default(),
        })
    }

    fn file(&self) -> PathBuf {
        listen_auth_path(&self.state)
    }

    fn knock<S>(&mut self, stream: S, peer: SocketAddr)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.clear_ended();
        self.places.retain(|place| !place.is_closed());
        if self.places.len() >= KNOCKS_MAX {
            self.places.pop_front();
        }
        let (place, pushed_out) = oneshot::channel();
        self.places.push_back(place);
        let door = Arc::clone(&self.door);
        self.connections
            .spawn(attend(door, stream, peer, pushed_out));
    }

    fn clear_ended(&mut self) {
        while let Some(ended) = self.connections.try_join_next() {
            if let Ok(Err(why)) = ended {
                self.kept_out.all += 1;
                self.kept_out.wrong_secret += u64::from(why == WRONG_TOKEN);
            }
        }
    }

    /// Since the last call.
    fn kept_out(&mut self) -> KeptOut {
        self.clear_ended();
        mem::take(&mut self.kept_out)
    }

    /// Whether the file has another secret by now, which ends every connection. If the file is
    /// gone there is a new one. If it is no good any more, so is the listener.
    fn look(&mut self) -> Result<bool> {
        let auth = current_auth(&self.state)?;
        if auth == self.auth {
            return Ok(false);
        }
        self.door = Arc::new(Door::new(&auth, self.door.bridge.clone())?);
        self.auth = auth;
        self.connections = JoinSet::new();
        Ok(true)
    }

    fn invite(&self, address: SocketAddr, folder: &Path) -> Result<()> {
        // Else it would stay in the log of a container or of systemd.
        let secret = match io::stdout().is_terminal() {
            true => Some(secret_of(&self.auth)?.encode()),
            false => None,
        };
        let file = self.file();
        println!("{}", invitation(address, folder, &file, secret.as_deref()));
        Ok(())
    }
}

/// What to do on the other machine. It names the `file` with the secret, since a `maki serve
/// secret` with another env has another one.
fn invitation(address: SocketAddr, folder: &Path, file: &Path, secret: Option<&str>) -> String {
    let (who, host) = match address.ip() {
        ip if ip.is_unspecified() => (", on every network of this machine", ANY_ADDRESS.into()),
        ip => ("", ip.to_string()),
    };
    let port = address.port();
    let target = Target {
        machine: Machine::Port(Address { host, port }),
        folder: Some(folder.to_owned()),
    };
    let target = quoted(&target.to_string());
    let asks = match secret {
        Some(secret) => format!("It asks once for this secret:\n  {secret}"),
        None => "It asks once for the secret, which this shows here:\n  maki serve secret".into(),
    };
    let file = file.display();
    format!(
        "Listening on {address}{who}, with the secret in {file}\nOn the other machine run\n  maki --remote {target}\n{asks}"
    )
}

type Peer<S> = BufReader<TlsStream<S>>;

/// What it takes to come in.
struct Door {
    tls: TlsAcceptor,
    /// Of the token as a client writes it. Two sums are compared, so the time that takes says
    /// nothing of the token.
    token: Sha256Sum,
    bridge: Bridge,
}

impl Door {
    fn new(auth: &ListenAuth, bridge: Bridge) -> Result<Self> {
        let (certificate, key) = (decoded(&auth.certificate)?, decoded(&auth.key)?);
        // Not the text in the file as it is, which may be empty.
        let token = encode(secret_of(auth)?.token);
        Ok(Self {
            tls: listener_tls(certificate, key).context(BROKEN_AUTH)?,
            token: sum(token.as_bytes()),
            bridge,
        })
    }

    /// The error is for the log, so it is one of ours and never quotes the peer.
    async fn let_in<S>(&self, stream: S) -> Result<(Peer<S>, Hello), &'static str>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let accepted = self.tls.accept(stream).await;
        let stream = accepted.map_err(|_| NO_HANDSHAKE)?;
        // TLS lets a client pass that offers no protocol at all.
        if stream.get_ref().1.alpn_protocol() != Some(ALPN) {
            return Err(NO_ALPN);
        }
        let mut stream = BufReader::new(stream);
        let read = read_line::<Hello>(&mut stream, HELLO_MAX).await;
        let hello = read.map_err(|_| NO_HELLO)?;
        if sum(hello.token.as_bytes()) != self.token {
            say_last(&mut stream, &Answer::Refused(Refusal::Secret)).await;
            return Err(WRONG_TOKEN);
        }
        Ok((stream, hello))
    }
}

async fn say_last(stream: &mut (impl AsyncWrite + Unpin), answer: &Answer) {
    let _ = write_line(stream, answer).await;
    let _ = stream.shutdown().await;
}

/// One connection, from its first byte to its last. Once it is in nobody can push it out, as
/// `pushed_out` is gone by then. The error is why it was kept out.
async fn attend<S>(
    door: Arc<Door>,
    stream: S,
    peer: SocketAddr,
    pushed_out: oneshot::Receiver<()>,
) -> Result<(), &'static str>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let knocked = tokio::select! {
        knocked = timeout(KNOCK_LIMIT, door.let_in(stream)) => knocked.unwrap_or(Err(LATE)),
        _ = pushed_out => Err(PUSHED_OUT),
    };
    let (mut stream, hello) = knocked.inspect_err(|why| debug!(%peer, why, "kept out"))?;
    let begun = Instant::now();
    info!(%peer, folder = %hello.folder, redial = hello.redial, "let in");
    match door.bridge.open(&hello).await {
        Ok((open, warned)) => {
            if write_line(&mut stream, &Answer::Ok(warned)).await.is_ok() {
                carry(stream, open).await;
            }
        }
        Err(why) => {
            info!(%peer, why, "the host was not reached");
            say_last(&mut stream, &Answer::Failed(why)).await;
        }
    }
    info!(%peer, seconds = begun.elapsed().as_secs(), "gone");
    Ok(())
}

/// How who is in reaches the host of a folder.
#[derive(Clone)]
struct Bridge {
    /// The maki on the disk, so its wire is that of the hosts it starts, whatever runs here.
    executable: PathBuf,
    /// Where a folder that is not absolute starts, as with ssh.
    home: PathBuf,
}

/// Dropping it kills the bridge. The host goes on.
struct OpenBridge {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}

impl Bridge {
    fn command(&self, hello: &Hello) -> Command {
        let mut command = Command::new(&self.executable);
        command
            .args(BRIDGE_ARGS)
            .args(hello.redial.then_some(REDIAL))
            .args([END_OF_OPTIONS, &hello.folder])
            .current_dir(&self.home)
            .env_remove(AGENT_VAR)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Returns once the bridge reached the host, with what it warned of till then, or with what
    /// it said as it ended. The bridge has a time limit of its own.
    async fn open(&self, hello: &Hello) -> Result<(OpenBridge, String), String> {
        let spawned = self.command(hello).spawn();
        let mut child = spawned.map_err(|error| format!("{NO_BRIDGE}: {error}"))?;
        let (Some(input), Some(mut output), Some(errors)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(NO_BRIDGE.to_owned());
        };
        let mut words = Words {
            errors,
            said: Vec::new(),
        };
        let is_reached = {
            let mut first = pin!(output.read_u8());
            let first = tokio::select! {
                // What it warned of came ahead of the byte, so it is read ahead of it too.
                biased;
                () = words.listen() => first.await,
                first = &mut first => first,
            };
            matches!(first, Ok(REACHED))
        };
        if is_reached {
            let warned = words.text();
            // Read on, or a bridge that says much would stand still.
            tokio::spawn(async move { words.listen().await });
            let open = OpenBridge {
                child,
                input,
                output,
            };
            return Ok((open, warned));
        }
        let _ = timeout(WORDS_LIMIT, words.listen()).await;
        Err(match words.text() {
            words if words.is_empty() => NO_WORDS.to_owned(),
            words => words,
        })
    }
}

/// The last of what a bridge says on stderr.
struct Words {
    errors: ChildStderr,
    said: Vec<u8>,
}

impl Words {
    /// To the end. Nothing is lost if it is dropped before.
    async fn listen(&mut self) {
        let mut chunk = [0; READ_SIZE];
        while let Ok(read @ 1..) = self.errors.read(&mut chunk).await {
            self.said.extend_from_slice(&chunk[..read]);
            let too_many = self.said.len().saturating_sub(WORDS_MAX);
            self.said.drain(..too_many);
        }
    }

    fn text(&self) -> String {
        let plain = plain_text(&String::from_utf8_lossy(&self.said));
        plain.trim().to_owned()
    }
}

/// Until either side ends. The bridge ends by itself once its input did.
async fn carry(stream: impl AsyncRead + AsyncWrite, open: OpenBridge) {
    let OpenBridge {
        child: _child,
        mut input,
        mut output,
    } = open;
    let (mut from_peer, mut to_peer) = split(stream);
    let up = async move {
        let sent = copy(&mut from_peer, &mut input).await;
        // Closes the pipe, which a shutdown does not.
        drop(input);
        sent
    };
    let down = async {
        let _ = copy(&mut output, &mut to_peer).await;
        let _ = to_peer.shutdown().await;
    };
    tokio::pin!(up, down);
    tokio::select! {
        () = &mut down => {}
        sent = &mut up => {
            if sent.is_ok() {
                let _ = timeout(PARTING_LIMIT, down).await;
            }
        }
    }
}

/// `maki serve secret`
pub fn secret(state: &StateDir, new: bool) -> Result<()> {
    let auth = if new {
        renewed_auth(state)?
    } else {
        current_auth(state)?
    };
    println!("{}", secret_of(&auth)?.encode());
    if new {
        eprintln!("{}", renewed_in(&listen_auth_path(state)));
    }
    Ok(())
}

/// This command cannot tell whether a listener reads `file`.
fn renewed_in(file: &Path) -> String {
    let (file, seconds) = (file.display(), LOOK_INTERVAL.as_secs());
    format!(
        "The new secret is in {file}\nA listener that named this file as it started takes only the new one from now on, and drops who is connected within {seconds} seconds. {HOSTS_GO_ON}"
    )
}

/// What the file holds, made if there is none.
fn current_auth(state: &StateDir) -> Result<ListenAuth> {
    match load_listen_auth(state).context(NO_AUTH)? {
        Some(auth) => Ok(auth),
        None => renewed_auth(state),
    }
}

/// Another key too, since whoever read the file has the old one.
fn renewed_auth(state: &StateDir) -> Result<ListenAuth> {
    let mut token = Token::default();
    getrandom::fill(&mut token).map_err(|error| eyre!("{NO_RANDOM}: {error}"))?;
    let CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed([CERTIFICATE_NAME.to_owned()]).context(NO_KEY)?;
    let auth = ListenAuth {
        key: encode(signing_key.serialize_der()),
        certificate: encode(cert.der()),
        token: encode(token),
    };
    save_listen_auth(state, &auth).context(NOT_SAVED)?;
    Ok(auth)
}

fn secret_of(auth: &ListenAuth) -> Result<Secret> {
    let token = decoded(&auth.token)?;
    Ok(Secret {
        token: token.try_into().map_err(|_| eyre!(BROKEN_AUTH))?,
        fingerprint: sum(&decoded(&auth.certificate)?),
    })
}

fn decoded(text: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).context(BROKEN_AUTH)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs::{self, Permissions};
    use std::iter;
    use std::net::{IpAddr, Ipv4Addr};
    use std::os::unix::fs::PermissionsExt;

    use clap::Parser;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::io::{AsyncBufReadExt, DuplexStream, duplex};
    use tokio_rustls::client::TlsStream as ClientStream;

    use super::super::knock::{ANSWER_MAX, client_tls, connect};
    use super::*;
    use crate::cli::{Cli, Command as MakiCommand};

    const SAME: &str = "a new secret kept something of the old one";
    const STARTED: &str = "a bridge was started for a stranger";
    const TOLD: &str = "a stranger was told something";
    const NOT_IN_TIME: &str = "the connection was not closed on time";
    const NOT_SEEN: &str = "the new secret was not seen";
    const STILL_UP: &str = "a connection outlived its client";
    const KILLED: &str = "the bridge was killed before it could end by itself";
    const NOT_ATTACH: &str = "maki takes the bridge for another command";
    const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    const BUFFER: usize = 64 * 1024;
    const MAKI: &str = "maki";
    const EXECUTABLE_MODE: u32 = 0o700;
    const SHARED_MODE: u32 = 0o644;
    const STATE: &str = "state";
    const AUTH_FILE: &str = "auth/maki-listen.json";
    const CALLS: &str = "calls";
    const ACT: &str = "act";
    /// Notes its arguments where it was started, then does what [`ACT`] says.
    const FAKE_MAKI: &str = "#!/bin/sh\nprintf '%s\\n' \"$@\" >>calls\n. ./act\n";
    /// Reached a host that says everything back.
    const ECHO: &str = "echo; exec cat";
    const FOLDER: &str = "src/app";
    const ODD_FOLDER: &str = r#"-rf; echo "it's" $(id)"#;
    const PING: &str = "ping\n";
    const REFUSED: &str = "{\"refused\":\"secret\"}\n";
    const GET: &str = "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    const TLS_ALERT_LEN: usize = 7;
    /// The start of a handshake record of 512 bytes.
    const HALF_A_HANDSHAKE: [u8; 6] = [0x16, 3, 1, 2, 0, 1];
    const DRIP: Duration = Duration::from_secs(1);
    const SECRET: &str = "s3cret";
    const FILE: &str = "/state/auth/maki-listen.json";
    const STOPS_HOSTS: &str = "`maki serve stop`";
    const PUSHED_OUT_LATER: &str = "a client that was in was pushed out";

    fn state() -> (TempDir, StateDir) {
        let dir = TempDir::new().unwrap();
        let state = StateDir::from_path(dir.path().to_owned());
        (dir, state)
    }

    #[test]
    fn a_new_secret_has_another_key_and_token() {
        let (_dir, state) = state();
        let old = current_auth(&state).unwrap();

        secret(&state, true).unwrap();

        let new = current_auth(&state).unwrap();
        assert!(new.key != old.key, "{SAME}");
        assert!(new.token != old.token, "{SAME}");
        let (new, old) = (secret_of(&new).unwrap(), secret_of(&old).unwrap());
        assert_ne!(new.fingerprint, old.fingerprint, "{SAME}");
    }

    /// Who made it for a listener with another file, or against somebody who left a run behind,
    /// has to know.
    #[test]
    fn a_new_secret_says_where_it_is_and_what_goes_on() {
        let said = renewed_in(Path::new(FILE));
        assert!(said.contains(FILE), "{said}");
        assert!(said.contains(STOPS_HOSTS), "{said}");
    }

    /// Else each start of the listener would lock everybody out.
    #[test]
    fn the_secret_stays_until_somebody_wants_a_new_one() {
        let (_dir, state) = state();
        let made = secret_of(&current_auth(&state).unwrap()).unwrap();

        secret(&state, false).unwrap();

        let kept = secret_of(&current_auth(&state).unwrap()).unwrap();
        assert_eq!(kept.encode(), made.encode());
    }

    type Client = BufReader<ClientStream<DuplexStream>>;

    /// A port whose bridge is a script. No network is in it.
    struct Listener {
        dir: TempDir,
        state: StateDir,
        port: Port,
    }

    impl Listener {
        fn new(act: &str) -> Self {
            let dir = TempDir::new().unwrap();
            let executable = dir.path().join(MAKI);
            fs::write(&executable, FAKE_MAKI).unwrap();
            fs::set_permissions(&executable, Permissions::from_mode(EXECUTABLE_MODE)).unwrap();
            fs::write(dir.path().join(ACT), act).unwrap();
            let state = StateDir::from_path(dir.path().join(STATE));
            let home = dir.path().to_owned();
            let port = Port::new(state.clone(), Bridge { executable, home }).unwrap();
            Self { dir, state, port }
        }

        /// What a client with the secret says.
        fn hello(&self) -> Hello {
            Hello {
                token: self.port.auth.token.clone(),
                folder: FOLDER.to_owned(),
                redial: false,
            }
        }

        fn knocks(&mut self) -> DuplexStream {
            let (near, far) = duplex(BUFFER);
            self.port.knock(far, PEER);
            near
        }

        async fn shakes_hands(&mut self) -> Client {
            let secret = secret_of(&self.port.auth).unwrap();
            let config = client_tls(secret.fingerprint).unwrap();
            BufReader::new(connect(config, self.knocks()).await.unwrap())
        }

        async fn greets(&mut self, hello: &Hello) -> (Client, Answer) {
            let mut client = self.shakes_hands().await;
            write_line(&mut client, hello).await.unwrap();
            let answer = read_line(&mut client, ANSWER_MAX).await.unwrap();
            (client, answer)
        }

        async fn comes_in(&mut self) -> Client {
            let hello = self.hello();
            let (client, answer) = self.greets(&hello).await;
            assert_eq!(answer, Answer::Ok(String::new()));
            client
        }

        /// The arguments of every bridge that started.
        fn calls(&self) -> Vec<String> {
            let calls = fs::read_to_string(self.dir.path().join(CALLS)).unwrap_or_default();
            calls.lines().map(str::to_owned).collect()
        }
    }

    /// All that comes until the listener hangs up, in whatever way.
    async fn rest_of(mut stream: impl AsyncRead + Unpin) -> String {
        let mut said = Vec::new();
        let _ = stream.read_to_end(&mut said).await;
        String::from_utf8_lossy(&said).into_owned()
    }

    #[test_case(FOLDER, false, &["attach", "--stdio", "--", FOLDER] ; "a_first_dial")]
    #[test_case(ODD_FOLDER, true, &["attach", "--stdio", "--redial", "--", ODD_FOLDER] ; "a_redial_to_an_odd_folder")]
    #[tokio::test]
    async fn who_has_the_secret_talks_to_a_bridge(folder: &str, redial: bool, args: &[&str]) {
        let mut listener = Listener::new(ECHO);
        let hello = Hello {
            folder: folder.to_owned(),
            redial,
            ..listener.hello()
        };

        let (mut client, answer) = listener.greets(&hello).await;
        assert_eq!(answer, Answer::Ok(String::new()));
        client.write_all(PING.as_bytes()).await.unwrap();
        client.flush().await.unwrap();
        let mut said = String::new();
        client.read_line(&mut said).await.unwrap();

        assert_eq!(said, PING);
        assert_eq!(listener.calls(), args);
    }

    /// The fake maki takes any arguments, and the real one has to take these.
    #[test]
    fn maki_knows_the_arguments_of_the_bridge() {
        let listener = Listener::new(ECHO);
        let hello = Hello {
            folder: ODD_FOLDER.to_owned(),
            redial: true,
            ..listener.hello()
        };
        let command = listener.port.door.bridge.command(&hello);

        let args = iter::once(OsStr::new(MAKI)).chain(command.as_std().get_args());
        let cli = Cli::try_parse_from(args).unwrap();

        let Some(MakiCommand::Attach { redial, folder, .. }) = cli.command else {
            panic!("{NOT_ATTACH}");
        };
        assert!(redial);
        assert_eq!(folder, Path::new(ODD_FOLDER));
    }

    fn line_of(hello: &Hello) -> String {
        serde_json::to_string(hello).unwrap() + "\n"
    }

    fn another_token(hello: Hello) -> String {
        let token = encode(Token::default());
        line_of(&Hello { token, ..hello })
    }

    fn half_a_token(hello: Hello) -> String {
        let token = hello.token[1..].to_owned();
        line_of(&Hello { token, ..hello })
    }

    fn an_empty_token(hello: Hello) -> String {
        let token = String::new();
        line_of(&Hello { token, ..hello })
    }

    fn no_token(_hello: Hello) -> String {
        "{\"folder\":\"src/app\",\"redial\":false}\n".to_owned()
    }

    fn no_json(hello: Hello) -> String {
        hello.token + "\n"
    }

    fn too_long(hello: Hello) -> String {
        let folder = "a".repeat(HELLO_MAX as usize);
        line_of(&Hello { folder, ..hello })
    }

    #[test_case(another_token, REFUSED ; "another_token")]
    #[test_case(half_a_token, REFUSED ; "half_a_token")]
    #[test_case(an_empty_token, REFUSED ; "an_empty_token")]
    #[test_case(no_token, "" ; "no_token")]
    #[test_case(no_json, "" ; "no_json")]
    #[test_case(too_long, "" ; "the_right_token_in_a_line_too_long")]
    #[tokio::test]
    async fn nothing_starts_without_the_token(line: fn(Hello) -> String, answer: &str) {
        let mut listener = Listener::new(ECHO);
        let line = line(listener.hello());
        let mut client = listener.shakes_hands().await;

        let _ = client.write_all(line.as_bytes()).await;
        let _ = client.flush().await;

        assert_eq!(rest_of(client).await, answer, "{TOLD}");
        assert!(listener.calls().is_empty(), "{STARTED}");
    }

    /// As when a web page asks for something on localhost.
    #[tokio::test]
    async fn http_gets_no_answer() {
        let mut listener = Listener::new(ECHO);
        let mut browser = listener.knocks();

        browser.write_all(GET.as_bytes()).await.unwrap();

        assert!(rest_of(browser).await.len() <= TLS_ALERT_LEN, "{TOLD}");
        assert!(listener.calls().is_empty(), "{STARTED}");
    }

    /// Even with the right token.
    #[test_case(Some("http/1.1") ; "of_a_browser")]
    #[test_case(None ; "without_a_name")]
    #[tokio::test]
    async fn another_protocol_is_out(protocol: Option<&str>) {
        let mut listener = Listener::new(ECHO);
        let hello = listener.hello();
        let secret = secret_of(&listener.port.auth).unwrap();
        let mut config = client_tls(secret.fingerprint).unwrap();
        config.alpn_protocols = protocol.into_iter().map(Into::into).collect();

        if let Ok(stream) = connect(config, listener.knocks()).await {
            let mut client = BufReader::new(stream);
            let _ = write_line(&mut client, &hello).await;
            assert_eq!(rest_of(client).await, "", "{TOLD}");
        }

        assert!(listener.calls().is_empty(), "{STARTED}");
    }

    enum Stall {
        Silence,
        HalfAHandshake,
        NoHello,
        HalfAHello,
        /// A byte now and then buys no more time.
        Drip,
    }

    #[test_case(Stall::Silence ; "says_nothing")]
    #[test_case(Stall::HalfAHandshake ; "half_a_handshake")]
    #[test_case(Stall::NoHello ; "nothing_after_the_handshake")]
    #[test_case(Stall::HalfAHello ; "a_line_without_an_end")]
    #[test_case(Stall::Drip ; "a_byte_now_and_then")]
    #[tokio::test(start_paused = true)]
    async fn who_takes_too_long_is_out(stall: Stall) {
        let mut listener = Listener::new(ECHO);
        let hello = line_of(&listener.hello());
        let begun = Instant::now();

        let said = match stall {
            Stall::Silence => rest_of(listener.knocks()).await,
            Stall::HalfAHandshake => {
                let mut stream = listener.knocks();
                stream.write_all(&HALF_A_HANDSHAKE).await.unwrap();
                rest_of(stream).await
            }
            Stall::NoHello => rest_of(listener.shakes_hands().await).await,
            Stall::HalfAHello => {
                let mut client = listener.shakes_hands().await;
                client.write_all(hello.trim_end().as_bytes()).await.unwrap();
                client.flush().await.unwrap();
                rest_of(client).await
            }
            Stall::Drip => {
                let mut client = listener.shakes_hands().await;
                while client.write_all(b" ").await.is_ok() && client.flush().await.is_ok() {
                    sleep(DRIP).await;
                }
                rest_of(client).await
            }
        };

        let took = begun.elapsed();
        let on_time = KNOCK_LIMIT..KNOCK_LIMIT * 2;
        assert!(on_time.contains(&took), "{NOT_IN_TIME}: {took:?}");
        assert_eq!(said, "", "{TOLD}");
        assert!(listener.calls().is_empty(), "{STARTED}");
    }

    #[tokio::test(start_paused = true)]
    async fn one_too_many_pushes_out_the_oldest_alone() {
        let mut listener = Listener::new(ECHO);
        let oldest = listener.knocks();
        let others: Vec<_> = (1..KNOCKS_MAX).map(|_| listener.knocks()).collect();
        let begun = Instant::now();

        let _heard = listener.shakes_hands().await;
        rest_of(oldest).await;
        assert_eq!(begun.elapsed(), Duration::ZERO, "{NOT_IN_TIME}");

        for stream in others {
            rest_of(stream).await;
            assert!(begun.elapsed() >= KNOCK_LIMIT, "{NOT_IN_TIME}");
        }
    }

    #[tokio::test]
    async fn knocks_that_were_kept_out_are_counted_once() {
        let mut listener = Listener::new(ECHO);
        let hello = Hello {
            token: encode(Token::default()),
            ..listener.hello()
        };
        let (refused, _) = listener.greets(&hello).await;
        rest_of(refused).await;
        let mut browser = listener.knocks();
        browser.write_all(GET.as_bytes()).await.unwrap();
        rest_of(browser).await;
        let _in = listener.comes_in().await;

        let counted = KeptOut {
            all: 2,
            wrong_secret: 1,
        };
        assert_eq!(listener.port.kept_out(), counted);
        assert_eq!(listener.port.kept_out(), KeptOut::default());
    }

    #[tokio::test]
    async fn who_is_in_takes_no_place() {
        let mut listener = Listener::new(ECHO);
        let mut clients = Vec::new();
        for _ in 0..=KNOCKS_MAX {
            clients.push(listener.comes_in().await);
        }
        for mut client in clients {
            client.write_all(PING.as_bytes()).await.unwrap();
            client.flush().await.unwrap();
            let mut said = String::new();
            client.read_line(&mut said).await.unwrap();
            assert_eq!(said, PING, "{PUSHED_OUT_LATER}");
        }
    }

    fn renewed(state: &StateDir) {
        secret(state, true).unwrap();
    }

    fn deleted(state: &StateDir) {
        fs::remove_file(state.path().join(AUTH_FILE)).unwrap();
    }

    #[test_case(renewed ; "by_command")]
    #[test_case(deleted ; "by_deleting_the_file")]
    #[tokio::test]
    async fn a_new_secret_drops_who_is_connected(revoke: fn(&StateDir)) {
        let mut listener = Listener::new(ECHO);
        let old = listener.hello();
        let client = listener.comes_in().await;
        let knocking = listener.shakes_hands().await;
        assert!(!listener.port.look().unwrap());

        revoke(&listener.state);

        assert!(listener.port.look().unwrap(), "{NOT_SEEN}");
        assert_eq!(rest_of(client).await, "");
        assert_eq!(rest_of(knocking).await, "");
        let (_, answer) = listener.greets(&old).await;
        assert_eq!(answer, Answer::Refused(Refusal::Secret));
        listener.comes_in().await;
    }

    #[tokio::test]
    async fn a_file_others_can_read_ends_the_listener() {
        let mut listener = Listener::new(ECHO);
        let file = listener.state.path().join(AUTH_FILE);

        fs::set_permissions(file, Permissions::from_mode(SHARED_MODE)).unwrap();

        assert!(listener.port.look().is_err());
        let bridge = listener.port.door.bridge.clone();
        assert!(Port::new(listener.state, bridge).is_err());
    }

    #[test_case("printf 'no \\033[31mfolder\\n' >&2; exit 1", "no folder" ; "in_plain_words")]
    #[test_case("exit 1", NO_WORDS ; "without_a_word")]
    #[test_case("echo surprise", NO_WORDS ; "with_another_first_line")]
    #[tokio::test]
    async fn a_bridge_that_fails_tells_who_has_the_secret(act: &str, words: &str) {
        let mut listener = Listener::new(act);
        let hello = listener.hello();

        let (client, answer) = listener.greets(&hello).await;

        assert_eq!(answer, Answer::Failed(words.to_owned()));
        assert_eq!(rest_of(client).await, "");
    }

    /// Like one about a login shell that kept its keys from the host.
    #[tokio::test]
    async fn a_warning_of_a_bridge_that_starts_reaches_the_client() {
        let mut listener = Listener::new("printf 'no \\033[31mkeys\\n' >&2; echo; exec cat");
        let hello = listener.hello();

        let (_client, answer) = listener.greets(&hello).await;

        assert_eq!(answer, Answer::Ok("no keys".to_owned()));
    }

    #[tokio::test]
    async fn the_end_of_the_host_ends_the_connection() {
        let mut listener = Listener::new("echo; echo ping");

        let client = listener.comes_in().await;

        assert_eq!(rest_of(client).await, PING);
    }

    #[tokio::test]
    async fn the_end_of_the_client_reaches_the_bridge() {
        let mut listener = Listener::new("echo; cat >/dev/null; echo ping");
        let mut client = listener.comes_in().await;

        client.shutdown().await.unwrap();

        assert_eq!(rest_of(client).await, PING, "{KILLED}");
    }

    #[tokio::test]
    async fn a_client_that_is_gone_ends_the_connection() {
        let mut listener = Listener::new(ECHO);
        let client = listener.comes_in().await;

        drop(client);

        let ended = listener.port.connections.join_next().await;
        assert!(ended.is_some_and(|ended| ended.is_ok()), "{STILL_UP}");
    }

    #[test_case("100.64.0.5:7777", "maki://100.64.0.5/srv/app" ; "an_address")]
    #[test_case("100.64.0.5:80", "maki://100.64.0.5:80/srv/app" ; "with_a_port")]
    #[test_case("0.0.0.0:7777", "maki://ADDRESS/srv/app" ; "every_network")]
    #[test_case("[::1]:7777", "'maki://[::1]/srv/app'" ; "ipv6")]
    fn the_secret_is_shown_on_a_terminal_alone(address: &str, target: &str) {
        let address = address.parse().unwrap();
        let (folder, file) = (Path::new("/srv/app"), Path::new(FILE));

        let seen = invitation(address, folder, file, Some(SECRET));
        let logged = invitation(address, folder, file, None);

        for said in [&seen, &logged] {
            assert!(said.contains(FILE), "{said}");
            assert!(
                said.contains(&format!("maki --remote {target}\n")),
                "{said}"
            );
        }
        assert!(seen.ends_with(SECRET), "{seen}");
        assert!(logged.ends_with("maki serve secret"), "{logged}");
    }
}
