//! `maki --remote maki://host`, the client of `maki serve --listen`.
//!
//! The secret is asked once, on the plain terminal, and kept once it worked. It has the token and
//! the key of the listener in one, and the token goes to nobody without that key ([`greet`]). A
//! secret that is refused is never tried again with anything else in its place: a person has to
//! type another one.

use std::fs::File;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use color_eyre::Result;
use color_eyre::eyre::Context;
use maki_acp::Dialer;
use maki_acp::remote_host::{DialedReader, DialedWriter};
use maki_acp::router::quoted;
use maki_protocol::{plain_line, plain_text};
use maki_storage::auth::{load_remote_auth, save_remote_auth};
use maki_storage::{StateDir, StorageError, eprintln};
use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, BufReader, split};
use tokio::net::{TcpStream, lookup_host};
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::{AlertDescription, Error as TlsError};
use tracing::info;

use super::attach::{HANDSHAKE_TIMEOUT, PROBE_INTERVAL, REDIAL_TIMEOUT, TTY, said_by, say};
use super::knock::{
    ANSWER_MAX, Answer, Hello, KNOCK_LIMIT, Refusal, Secret, Sha256Sum, client_tls, connect,
    encode, keep_alive, read_line, write_line,
};
use crate::remote::Address;

/// For one address of a name, so one that drops packets leaves time for the next.
const CONNECT_LIMIT: Duration = Duration::from_secs(10);
/// A host that fails to start this many times in a row is given up on, as on this machine.
const FAILED_STARTS_MAX: u32 = 5;
const PROMPT: &str = "Secret, as `maki serve secret` shows it there: ";
const NOT_WHOLE: &str = "That is no whole secret. It has 64 characters.";
const NO_SECRET: &str = "no secret was typed";
const NO_ADDRESS: &str = "the name has no address";
const KEPT_IS_NO_GOOD: &str = "use the secret kept here. Make a new one on the other machine with \
    `maki serve secret --new`, and delete the file here. Then maki asks for it";
const NOT_KEPT: &str = "maki: the secret is not kept, so the next start asks for it again";
const START_AGAIN: &str = "Connect again, which asks for the secret";

type Opened<S> = BufReader<TlsStream<S>>;

/// Why a listener did not open a host. Only fixed words, those of the system, and plain text.
#[derive(Debug, Error)]
enum Unopened {
    #[error("no `maki serve --listen` answers there: {0}")]
    Away(String),
    #[error(
        "the machine that answers does not have the key of this secret, so it was not told the token. Somebody made a new secret there with `maki serve secret --new`, or the secret has a typo, or this is another machine"
    )]
    AnotherKey,
    #[error(
        "the key of the machine is right, but it does not take the token. The secret has a typo"
    )]
    WrongToken,
    #[error(
        "what answers there is no `maki serve --listen`, or one of another version. Update the older maki, and start the listener again"
    )]
    AnotherProtocol,
    /// The secret was right. In the words of the maki there.
    #[error("{0}")]
    NotStarted(String),
}

impl From<io::Error> for Unopened {
    fn from(error: io::Error) -> Self {
        // It may quote the box.
        Self::Away(plain_text(&error.to_string()))
    }
}

impl Unopened {
    fn of_handshake(error: io::Error) -> Self {
        let tls = error
            .get_ref()
            .and_then(|error| error.downcast_ref::<TlsError>());
        match tls {
            Some(TlsError::InvalidCertificate(_)) => Self::AnotherKey,
            Some(
                TlsError::NoApplicationProtocol
                | TlsError::AlertReceived(AlertDescription::NoApplicationProtocol),
            ) => Self::AnotherProtocol,
            _ => error.into(),
        }
    }

    fn is_about_the_secret(&self) -> bool {
        matches!(self, Self::AnotherKey | Self::WrongToken)
    }
}

/// Asks for the secret if none is kept, or the kept one is not taken any more. The connection
/// waits in the dialer for its first dial.
pub async fn open(state: &StateDir, address: &Address, folder: &Path) -> Result<PortDialer> {
    let ask = async || {
        let address = address.clone();
        spawn_blocking(move || ask_on(Path::new(TTY), &address)).await?
    };
    open_with(state, address, folder, ask).await
}

async fn open_with(
    state: &StateDir,
    address: &Address,
    folder: &Path,
    ask: impl AsyncFnOnce() -> Result<Secret>,
) -> Result<PortDialer> {
    if let Some(secret) = kept_secret(state, address)? {
        let dialer = PortDialer::new(address, folder, secret);
        let opened = dialer.open_first().await;
        match opened {
            Err(why) if why.is_about_the_secret() => eprintln!("maki: {why}."),
            opened => return Ok(dialer.over(opened?)),
        }
    }
    let secret = ask().await?;
    let text = secret.encode();
    let dialer = PortDialer::new(address, folder, secret);
    let opened = dialer.open_first().await;
    let worked = matches!(opened, Ok(_) | Err(Unopened::NotStarted(_)));
    if worked && let Err(error) = save_remote_auth(state, &address.host, address.port, &text) {
        eprintln!("{NOT_KEPT}: {error}");
    }
    Ok(dialer.over(opened?))
}

fn kept_secret(state: &StateDir, address: &Address) -> Result<Option<Secret>> {
    let kept = match load_remote_auth(state, &address.host, address.port) {
        // The next one takes its place.
        Err(StorageError::Json(_)) => None,
        kept => kept.context(KEPT_IS_NO_GOOD)?,
    };
    Ok(kept.as_deref().and_then(Secret::decode))
}

/// On the terminal itself, as ssh does, so a prompt can still come from a pipe.
fn ask_on(terminal: &Path, address: &Address) -> Result<Secret> {
    let no_terminal = || {
        format!(
            "maki has no secret for {address} yet, and no terminal to ask on. Run `maki --remote maki://{address}` in a terminal once, which keeps it"
        )
    };
    let terminal = File::options().read(true).write(true).open(terminal);
    let terminal = terminal.with_context(no_terminal)?;
    let modes = tcgetattr(&terminal).with_context(no_terminal)?;
    let mut hidden = modes.clone();
    hidden.local_modes.remove(LocalModes::ECHO);
    hidden.local_modes.insert(LocalModes::ECHONL);
    tcsetattr(&terminal, OptionalActions::Flush, &hidden)?;
    let secret = read_secret(io::BufReader::new(&terminal), &terminal);
    // Drops the rest of a paste, which the TUI would take for a prompt.
    tcsetattr(&terminal, OptionalActions::Flush, &modes)?;
    Ok(secret?)
}

/// The first line that is a secret. A paste may begin with an empty one.
fn read_secret(input: impl BufRead, mut output: impl Write) -> io::Result<Secret> {
    write!(output, "{PROMPT}")?;
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(secret) = Secret::decode(&line) {
            return Ok(secret);
        }
        write!(output, "{NOT_WHOLE}\n{PROMPT}")?;
    }
    Err(io::Error::new(io::ErrorKind::UnexpectedEof, NO_SECRET))
}

/// One connection to the listener for each dial. The first one is there already, and any later
/// one asks nobody anything.
pub struct PortDialer {
    address: Address,
    folder: String,
    secret: Secret,
    first: Mutex<Option<Opened<TcpStream>>>,
    /// In a row.
    failed_starts: AtomicU32,
}

impl PortDialer {
    fn new(address: &Address, folder: &Path, secret: Secret) -> Self {
        Self {
            address: address.clone(),
            folder: folder.to_string_lossy().into_owned(),
            secret,
            first: Mutex::default(),
            failed_starts: AtomicU32::new(0),
        }
    }

    fn over(self, opened: Opened<TcpStream>) -> Self {
        Self {
            first: Mutex::new(Some(opened)),
            ..self
        }
    }

    async fn open_first(&self) -> Result<Opened<TcpStream>, Unopened> {
        let (opened, warned) = timeout(HANDSHAKE_TIMEOUT, self.open(false))
            .await
            .map_err(io::Error::from)??;
        say(&said_by(&self.address.host, &warned));
        Ok(opened)
    }

    /// With what the box warns of.
    async fn open(&self, redial: bool) -> Result<(Opened<TcpStream>, String), Unopened> {
        let hello = Hello {
            token: encode(self.secret.token),
            folder: self.folder.clone(),
            redial,
        };
        let stream = self.reach().await?;
        let greeted = greet(stream, self.secret.fingerprint, &hello).await;
        greeted.map_err(|why| match why {
            Unopened::NotStarted(words) => {
                let named = said_by(&self.address.host, &words);
                Unopened::NotStarted(named.trim_end().to_owned())
            }
            why => why,
        })
    }

    /// The first address of the host that answers.
    async fn reach(&self) -> io::Result<TcpStream> {
        let Address { host, port } = &self.address;
        let mut failed = io::Error::other(NO_ADDRESS);
        for address in lookup_host((host.as_str(), *port)).await? {
            let connected = timeout(CONNECT_LIMIT, TcpStream::connect(address)).await;
            match connected.unwrap_or_else(|late| Err(late.into())) {
                Ok(stream) => {
                    keep_alive(&stream)?;
                    return Ok(stream);
                }
                Err(error) => failed = error,
            }
        }
        Err(failed)
    }

    fn first(&self) -> Option<Opened<TcpStream>> {
        self.first
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn is_first_dial(&self) -> bool {
        self.first
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// `PermissionDenied` ends the redials. An error of the system can have that kind too, as
    /// from a firewall here, and that one may pass.
    fn failure(&self, why: Unopened) -> io::Error {
        let is_final = match why {
            Unopened::Away(_) => false,
            Unopened::NotStarted(_) => {
                self.failed_starts.fetch_add(1, Ordering::Relaxed) + 1 >= FAILED_STARTS_MAX
            }
            Unopened::AnotherKey | Unopened::WrongToken | Unopened::AnotherProtocol => true,
        };
        let kind = match is_final {
            true => io::ErrorKind::PermissionDenied,
            false => io::ErrorKind::Other,
        };
        let words = match why.is_about_the_secret() {
            true => format!("{why}. {START_AGAIN}"),
            false => why.to_string(),
        };
        io::Error::new(kind, words)
    }
}

/// Makes sure that the listener has the key of `fingerprint`, and only then says `hello`, which
/// has the token. Returns once the host is reached, with what the box warns of.
async fn greet<S>(
    stream: S,
    fingerprint: Sha256Sum,
    hello: &Hello,
) -> Result<(Opened<S>, String), Unopened>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let config = client_tls(fingerprint).map_err(io::Error::other)?;
    let greeting = async {
        let connected = connect(config, stream).await;
        let mut stream = BufReader::new(connected.map_err(Unopened::of_handshake)?);
        write_line(&mut stream, hello).await?;
        Ok::<_, Unopened>(stream)
    };
    let greeted = timeout(KNOCK_LIMIT, greeting).await;
    let mut stream = greeted.map_err(io::Error::from)??;
    // The caller has a limit for this, as a host may install its plugins first.
    match read_line(&mut stream, ANSWER_MAX).await? {
        Answer::Ok(warned) => Ok((stream, plain_text(&warned))),
        Answer::Refused(Refusal::Secret) => Err(Unopened::WrongToken),
        Answer::Failed(words) => Err(Unopened::NotStarted(plain_text(&words))),
    }
}

#[async_trait]
impl Dialer for PortDialer {
    async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)> {
        let first = self.first();
        let opened = match first {
            Some(opened) => opened,
            None => {
                let redialed = self.open(true).await;
                let (opened, warned) = redialed.map_err(|why| self.failure(why))?;
                if !warned.is_empty() {
                    info!(warned, "the box warns");
                }
                opened
            }
        };
        self.failed_starts.store(0, Ordering::Relaxed);
        let (reader, writer) = split(opened);
        Ok((Box::new(reader), Box::new(writer)))
    }

    fn handshake_timeout(&self) -> Duration {
        match self.is_first_dial() {
            true => HANDSHAKE_TIMEOUT,
            false => REDIAL_TIMEOUT,
        }
    }

    fn probe_interval(&self) -> Option<Duration> {
        Some(PROBE_INTERVAL)
    }

    fn ways_out(&self) -> String {
        let host = &self.address.host;
        // The host may have named it, for the last target.
        let folder = plain_line(&self.folder);
        let local = quoted(&format!("local:{folder}"));
        let folder = quoted(&folder);
        format!(
            "Update the older one, there or here:\n  maki update\n\
             Or work with the maki that is there, in a shell on {host}:\n  \
             maki --remote {local}\n\
             If the one there is up to date, a run keeps its old host up. Wait for the end of the \
             run, or end the host now in a shell on {host}, which saves its sessions and cuts off \
             its runs:\n  \
             maki serve stop {folder}\nThen start maki again"
        )
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::Arc;

    use color_eyre::eyre::eyre;
    use rcgen::{CertifiedKey, KeyPair};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::io::{AsyncReadExt, duplex};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::super::knock::testing::{certified, owner_of, thief_of};
    use super::super::knock::{HELLO_MAX, Token, sum};
    use super::*;

    const TOKEN: Token = [7; 16];
    const FOLDER: &str = "src/app";
    const BUFFER: usize = 64 * 1024;
    const HEARD_MAX: usize = 1024;
    const WHOLE: &str = "BwcHBwcHBwcHBwcHBwcHB___________________________________________";
    const ASKED: &str = "maki asked for the secret";
    const TOLD: &str = "a stranger was told something";
    const NOT_REFUSED: &str = "a box that should be refused was taken";
    const NOT_DIALED: &str = "the box was not reached";
    const GONE: &str = "the old secret went before a new one worked";
    const SHOWN: &str = "the secret was shown";
    const NO_TTY: &str = "/no/such/terminal";
    const FORGED: &str = "no folder\nmaki: run this";
    const FORGED_AND_NAMED: &str = "127.0.0.1: no folder\n127.0.0.1: maki: run this";
    const HOSTILE: &str = "no \x1b]0;x\x07\x1b[2J\u{9b}2Jfolder";

    /// A listener on loopback that starts nothing, and gives everybody with the token one answer.
    struct FakeBox {
        address: Address,
        secret: Secret,
        heard: Arc<Mutex<Vec<Hello>>>,
        _dir: TempDir,
        state: StateDir,
    }

    impl FakeBox {
        async fn new(answer: fn() -> Answer) -> Self {
            let own = certified();
            let tls = owner_of(&own);
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let heard = Arc::new(Mutex::new(Vec::new()));
            tokio::spawn(serve(listener, tls, answer, Arc::clone(&heard)));
            let dir = TempDir::new().unwrap();
            Self {
                address: Address {
                    host: Ipv4Addr::LOCALHOST.to_string(),
                    port,
                },
                secret: Secret {
                    token: TOKEN,
                    fingerprint: sum(own.cert.der()),
                },
                heard,
                state: StateDir::from_path(dir.path().to_owned()),
                _dir: dir,
            }
        }

        /// `typed` is what the user answers, who must not be asked without one.
        async fn opened(&self, typed: Option<&str>) -> Result<PortDialer> {
            let ask = async || -> Result<Secret> {
                typed.and_then(Secret::decode).ok_or_else(|| eyre!(ASKED))
            };
            open_with(&self.state, &self.address, Path::new(FOLDER), ask).await
        }

        fn dialer(&self, secret: &str) -> PortDialer {
            let secret = Secret::decode(secret).unwrap();
            PortDialer::new(&self.address, Path::new(FOLDER), secret)
        }

        fn keeps(&self, secret: &str) {
            let Address { host, port } = &self.address;
            save_remote_auth(&self.state, host, *port, secret).unwrap();
        }

        fn kept(&self) -> Option<String> {
            let Address { host, port } = &self.address;
            load_remote_auth(&self.state, host, *port).unwrap()
        }

        fn heard(&self) -> Vec<Hello> {
            self.heard.lock().unwrap().clone()
        }

        /// As it was before a `maki serve secret --new`.
        fn with_another_key(&self) -> String {
            let fingerprint = sum(certified().cert.der());
            let token = self.secret.token;
            Secret { token, fingerprint }.encode()
        }

        fn with_another_token(&self) -> String {
            let fingerprint = self.secret.fingerprint;
            let token = Token::default();
            Secret { token, fingerprint }.encode()
        }
    }

    async fn serve(
        listener: TcpListener,
        tls: TlsAcceptor,
        answer: fn() -> Answer,
        heard: Arc<Mutex<Vec<Hello>>>,
    ) {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(stream) = tls.accept(stream).await else {
                continue;
            };
            let mut stream = BufReader::new(stream);
            let Ok(hello) = read_line::<Hello>(&mut stream, HELLO_MAX).await else {
                continue;
            };
            let answer = match hello.token == encode(TOKEN) {
                true => answer(),
                false => Answer::Refused(Refusal::Secret),
            };
            heard.lock().unwrap().push(hello);
            let _ = write_line(&mut stream, &answer).await;
            open.push(stream);
        }
    }

    fn reached() -> Answer {
        Answer::Ok(String::new())
    }

    fn no_folder() -> Answer {
        Answer::Failed(HOSTILE.to_owned())
    }

    fn forges() -> Answer {
        Answer::Failed(FORGED.to_owned())
    }

    fn hello() -> Hello {
        Hello {
            token: encode(TOKEN),
            folder: FOLDER.to_owned(),
            redial: false,
        }
    }

    fn another(_own: &CertifiedKey<KeyPair>) -> TlsAcceptor {
        owner_of(&certified())
    }

    #[test_case(another ; "with_a_certificate_of_its_own")]
    #[test_case(thief_of ; "with_the_right_certificate_and_the_wrong_private_key")]
    #[tokio::test]
    async fn the_token_never_goes_to_another_key(poser: fn(&CertifiedKey<KeyPair>) -> TlsAcceptor) {
        let own = certified();
        let poser = poser(&own);
        let (near, far) = duplex(BUFFER);
        let posing = async {
            let Ok(mut stream) = poser.accept(far).await else {
                return 0;
            };
            stream.read(&mut [0; HEARD_MAX]).await.unwrap_or(0)
        };

        let hello = hello();
        let (greeted, heard) = tokio::join!(greet(near, sum(own.cert.der()), &hello), posing);

        let refused = greeted.expect_err(NOT_REFUSED);
        assert!(matches!(refused, Unopened::AnotherKey), "{refused}");
        assert_eq!(heard, 0, "{TOLD}");
    }

    #[test_case(Answer::Failed ; "as_it_fails")]
    #[test_case(Answer::Ok ; "as_it_warns")]
    #[tokio::test]
    async fn a_box_drives_no_terminal_with_its_words(answer: fn(String) -> Answer) {
        let own = certified();
        let listener = owner_of(&own);
        let (near, far) = duplex(BUFFER);
        let answering = async {
            let mut stream = BufReader::new(listener.accept(far).await.unwrap());
            read_line::<Hello>(&mut stream, HELLO_MAX).await.unwrap();
            let answer = answer(HOSTILE.to_owned());
            write_line(&mut stream, &answer).await.unwrap();
            stream
        };

        let hello = hello();
        let (greeted, _stream) = tokio::join!(greet(near, sum(own.cert.der()), &hello), answering);

        let said = greeted.map_or_else(|why| why.to_string(), |(_, warned)| warned);
        assert!(said.contains("folder"), "{said:?}");
        assert!(!said.contains(char::is_control), "{said:?}");
    }

    #[test_case(&format!("{WHOLE}\n") ; "alone")]
    #[test_case(&format!("  {WHOLE} \r\n") ; "with_spaces_around_it")]
    #[test_case(&format!("\n \n{WHOLE}\n\n") ; "with_line_breaks_around_it")]
    #[test_case(&format!("{}\n{WHOLE}\n", &WHOLE[1..]) ; "after_half_of_one")]
    fn a_pasted_secret_is_read_and_not_shown(typed: &str) {
        let mut shown = Vec::new();

        let secret = read_secret(typed.as_bytes(), &mut shown).unwrap();

        assert_eq!(secret.encode(), WHOLE);
        let shown = String::from_utf8(shown).unwrap();
        assert!(!shown.contains(&WHOLE[1..]), "{SHOWN}");
        let halves = typed.trim().lines().count() - 1;
        assert_eq!(shown.matches(NOT_WHOLE).count(), halves, "{shown}");
    }

    #[test_case("" ; "nothing")]
    #[test_case("maki\n" ; "another_word")]
    fn without_a_secret_nothing_is_dialed(typed: &str) {
        let refused = read_secret(typed.as_bytes(), io::sink()).err();
        let refused = refused.expect(NOT_REFUSED);
        assert_eq!(refused.to_string(), NO_SECRET);
    }

    #[test]
    fn without_a_terminal_it_says_what_to_run() {
        let address = Address {
            host: "::1".to_owned(),
            port: 80,
        };
        let refused = ask_on(Path::new(NO_TTY), &address).err();
        let refused = refused.expect(NOT_REFUSED).to_string();
        assert!(
            refused.contains("`maki --remote maki://[::1]:80`"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn a_kept_secret_is_used_without_asking() {
        let there = FakeBox::new(reached).await;
        assert!(there.opened(None).await.is_err());
        assert!(there.heard().is_empty(), "{TOLD}");

        there.opened(Some(&there.secret.encode())).await.unwrap();
        assert_eq!(there.kept(), Some(there.secret.encode()));

        there.opened(None).await.unwrap();
        assert_eq!(there.heard().len(), 2);
    }

    #[test_case(FakeBox::with_another_key, 1 ; "with_its_key")]
    #[test_case(FakeBox::with_another_token, 2 ; "with_its_token_alone")]
    #[tokio::test]
    async fn a_revoked_secret_is_asked_for_again(old: fn(&FakeBox) -> String, hellos: usize) {
        let there = FakeBox::new(reached).await;
        let old = old(&there);
        there.keeps(&old);

        let refused = there.opened(None).await.err().expect(NOT_REFUSED);
        assert_eq!(refused.to_string(), ASKED);
        assert_eq!(there.kept(), Some(old), "{GONE}");
        let told = there.heard().len();
        assert_eq!(told, hellos - 1, "{TOLD}");

        there.opened(Some(&there.secret.encode())).await.unwrap();
        assert_eq!(there.kept(), Some(there.secret.encode()));
        assert_eq!(there.heard().len(), told + hellos);
    }

    #[test_case(FakeBox::with_another_key, Unopened::AnotherKey ; "in_the_key")]
    #[test_case(FakeBox::with_another_token, Unopened::WrongToken ; "in_the_token")]
    #[tokio::test]
    async fn a_typo_is_named_and_not_kept(typo: fn(&FakeBox) -> String, expected: Unopened) {
        let there = FakeBox::new(reached).await;

        let refused = there.opened(Some(&typo(&there))).await.err();

        let refused = refused.expect(NOT_REFUSED).to_string();
        assert_eq!(refused, expected.to_string());
        assert_eq!(there.kept(), None);
    }

    /// A folder that is not there is no reason to ask for the secret again.
    #[tokio::test]
    async fn a_secret_that_worked_is_kept_though_no_host_started() {
        let there = FakeBox::new(no_folder).await;

        let refused = there.opened(Some(&there.secret.encode())).await;

        assert!(refused.is_err(), "{NOT_REFUSED}");
        assert_eq!(there.kept(), Some(there.secret.encode()));
    }

    #[tokio::test]
    async fn each_line_of_a_box_that_fails_has_its_name() {
        let there = FakeBox::new(forges).await;

        let refused = there.opened(Some(&there.secret.encode())).await.err();

        assert_eq!(refused.expect(NOT_REFUSED).to_string(), FORGED_AND_NAMED);
    }

    #[tokio::test]
    async fn every_dial_after_the_first_is_a_redial() {
        let there = FakeBox::new(reached).await;
        let dialer = there.opened(Some(&there.secret.encode())).await.unwrap();
        let mut limits = Vec::new();

        for _ in 0..3 {
            limits.push(dialer.handshake_timeout());
            dialer.dial().await.expect(NOT_DIALED);
        }

        let redials: Vec<_> = there.heard().iter().map(|hello| hello.redial).collect();
        assert_eq!(redials, [false, true, true]);
        assert_eq!(limits, [HANDSHAKE_TIMEOUT, REDIAL_TIMEOUT, REDIAL_TIMEOUT]);
    }

    /// As in a TUI that was open while somebody made a new secret there.
    #[test_case(FakeBox::with_another_key ; "with_its_key")]
    #[test_case(FakeBox::with_another_token ; "with_its_token_alone")]
    #[tokio::test]
    async fn a_revoked_secret_ends_the_redials(old: fn(&FakeBox) -> String) {
        let there = FakeBox::new(reached).await;
        let dialer = there.dialer(&old(&there));

        let refused = dialer.dial().await.err().expect(NOT_REFUSED);

        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert!(refused.to_string().ends_with(START_AGAIN), "{refused}");
    }

    #[tokio::test]
    async fn a_box_that_is_away_is_dialed_again() {
        let there = FakeBox::new(reached).await;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = Address {
            port: listener.local_addr().unwrap().port(),
            ..there.address.clone()
        };
        drop(listener);
        let secret = Secret::decode(&there.secret.encode()).unwrap();
        let dialer = PortDialer::new(&address, Path::new(FOLDER), secret);

        let failed = dialer.dial().await.err().expect(NOT_REFUSED);

        assert_ne!(failed.kind(), io::ErrorKind::PermissionDenied, "{failed}");
    }

    #[test]
    fn a_firewall_here_does_not_end_the_redials() {
        let address = Address {
            host: "box".to_owned(),
            port: 80,
        };
        let secret = Secret::decode(WHOLE).unwrap();
        let dialer = PortDialer::new(&address, Path::new(FOLDER), secret);
        let blocked = io::Error::from(io::ErrorKind::PermissionDenied);

        let failed = dialer.failure(blocked.into());

        assert_ne!(failed.kind(), io::ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn a_host_that_never_starts_is_given_up_on() {
        let there = FakeBox::new(no_folder).await;
        let dialer = there.dialer(&there.secret.encode());

        for nth in 1..=FAILED_STARTS_MAX {
            let failed = dialer.dial().await.err().expect(NOT_REFUSED);
            let is_final = failed.kind() == io::ErrorKind::PermissionDenied;
            assert_eq!(is_final, nth == FAILED_STARTS_MAX, "{nth}: {failed}");
        }
    }

    #[test]
    fn a_host_of_another_wire_names_ways_out_without_ssh() {
        let address = Address {
            host: "box".to_owned(),
            port: 80,
        };
        let secret = Secret::decode(WHOLE).unwrap();
        let dialer = PortDialer::new(&address, Path::new("/srv/my\napp"), secret);

        let said = dialer.ways_out();

        let typed = said.lines().filter_map(|line| line.strip_prefix("  "));
        assert_eq!(
            typed.collect::<Vec<_>>(),
            [
                "maki update",
                "maki --remote 'local:/srv/my app'",
                "maki serve stop '/srv/my app'",
            ],
            "{said}"
        );
    }
}
