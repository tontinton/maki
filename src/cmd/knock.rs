//! What both ends of the port agree on, `maki serve --listen` and the client of it.
//!
//! 1. TLS 1.3 with [`ALPN`]. The client knows the listener by its certificate alone.
//! 2. The client says [`Hello`], one line of JSON, and nothing more until it has the answer.
//! 3. The listener says [`Answer`], one line too. After `ok` come the bytes of the bridge.
//!
//! Another form of any of it needs another name in [`ALPN`].

use std::io;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::Resumption;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls13_signature};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::server::NoServerSessionStorage;
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, ServerConfig,
    SignatureScheme,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// No browser offers it, so a web page gets no further than the handshake.
pub const ALPN: &[u8] = b"maki/1";
/// What the bridge writes ahead of the wire once it reached the host: an empty line, which every
/// client skips.
pub const REACHED: u8 = b'\n';
/// The longest [`Hello`], its line end included.
pub const HELLO_MAX: u64 = 8 * 1024;
/// The longest [`Answer`]. It may hold the last words of a host that did not start.
pub const ANSWER_MAX: u64 = 64 * 1024;
/// For all a connection does before it is let in, so nobody holds a place for long.
pub const KNOCK_LIMIT: Duration = Duration::from_secs(10);
/// A peer whose machine sleeps says no goodbye. The listener would hold its host up for good.
const KEEPALIVE_TIME: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_RETRIES: u32 = 3;
/// TLS wants a name to connect to. Nobody checks it, and it is not sent.
const SERVER_NAME: &str = "maki";
const TLS12_SPOKEN: &str = "TLS 1.2 is not spoken here";

pub type Token = [u8; 16];
pub type Sha256Sum = [u8; 32];

/// What a person carries from the listener to a client. No `Debug` and no `Display`, so it ends
/// up in no log.
pub struct Secret {
    pub token: Token,
    /// The [`sum`] of the certificate, by which the client knows the listener.
    pub fingerprint: Sha256Sum,
}

impl Secret {
    pub fn encode(&self) -> String {
        encode([&self.token[..], &self.fingerprint[..]].concat())
    }

    /// `None` for anything but a whole secret. White space around it comes with a paste.
    pub fn decode(text: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(text.trim()).ok()?;
        let (token, fingerprint) = bytes.split_first_chunk()?;
        Some(Self {
            token: *token,
            fingerprint: fingerprint.try_into().ok()?,
        })
    }
}

pub fn encode(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn sum(bytes: &[u8]) -> Sha256Sum {
    Sha256::digest(bytes).into()
}

/// The one thing a client says before it is let in. No `Debug`, as it has the token.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    /// The token of the [`Secret`], in [`encode`]d form.
    pub token: String,
    /// From the home there, unless it is absolute.
    pub folder: String,
    /// The client was here before.
    pub redial: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    /// The host was reached. With what the bridge warned of, which is mostly nothing.
    Ok(String),
    Refused(Refusal),
    /// The secret was right, and the host was not reached. In the words of the bridge.
    Failed(String),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Refusal {
    Secret,
}

/// One line of at most `max` bytes. The error may quote the peer.
pub async fn read_line<T: DeserializeOwned>(
    stream: &mut (impl AsyncBufRead + Unpin),
    max: u64,
) -> io::Result<T> {
    let mut line = Vec::new();
    stream.take(max).read_until(b'\n', &mut line).await?;
    if !line.ends_with(b"\n") {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(serde_json::from_slice(&line)?)
}

pub async fn write_line(
    stream: &mut (impl AsyncWrite + Unpin),
    line: &impl Serialize,
) -> io::Result<()> {
    let mut json = serde_json::to_vec(line)?;
    json.push(b'\n');
    stream.write_all(&json).await?;
    stream.flush().await
}

/// Has a peer that is gone noticed within a minute, whether or not data is under way.
pub fn keep_alive(stream: &TcpStream) -> io::Result<()> {
    // Most of what goes over the wire is short, and somebody waits for it.
    stream.set_nodelay(true)?;
    let socket = SockRef::from(stream);
    let probes = TcpKeepalive::new()
        .with_time(KEEPALIVE_TIME)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_RETRIES);
    socket.set_tcp_keepalive(&probes)?;
    // No probe goes out while data waits for its acknowledgement, and Linux sends that again
    // for some 15 minutes.
    #[cfg(target_os = "linux")]
    socket.set_tcp_user_timeout(Some(
        KEEPALIVE_TIME + KEEPALIVE_INTERVAL * KEEPALIVE_RETRIES,
    ))?;
    Ok(())
}

/// `certificate` in DER and `key` in PKCS #8. There is one version and one protocol, and no
/// session to take up again, so nothing that was recorded is of use. Early data is off unless
/// a config turns it on.
pub fn listener_tls(certificate: Vec<u8>, key: Vec<u8>) -> Result<TlsAcceptor, TlsError> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certificate)],
            PrivatePkcs8KeyDer::from(key).into(),
        )?;
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Takes the listener with the certificate of this `fingerprint` and no other.
pub fn client_tls(fingerprint: Sha256Sum) -> Result<ClientConfig, TlsError> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let pinned = Pinned {
        fingerprint,
        algorithms: provider.signature_verification_algorithms,
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(pinned))
        .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.resumption = Resumption::disabled();
    config.enable_sni = false;
    Ok(config)
}

/// Once it returns, `stream` ends at the listener of `config`, so the token may go out.
pub async fn connect<S: AsyncRead + AsyncWrite + Unpin>(
    config: ClientConfig,
    stream: S,
) -> io::Result<TlsStream<S>> {
    let name = ServerName::try_from(SERVER_NAME).map_err(io::Error::other)?;
    let connector = TlsConnector::from(Arc::new(config));
    connector.connect(name, stream).await
}

/// Names, dates and issuers say nothing here.
#[derive(Debug)]
struct Pinned {
    fingerprint: Sha256Sum,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if sum(end_entity) != self.fingerprint {
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General(TLS12_SPOKEN.to_owned()))
    }

    /// The certificate is no secret. This proves that the peer has its key.
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Listeners that are what they say, and one that is not.
#[cfg(test)]
pub mod testing {
    use rcgen::{CertifiedKey, KeyPair};
    use tokio_rustls::rustls::sign::{CertifiedKey as SigningCertificate, SingleCertAndKey};

    use super::*;

    pub fn certified() -> CertifiedKey<KeyPair> {
        rcgen::generate_simple_self_signed([SERVER_NAME.to_owned()]).unwrap()
    }

    pub fn owner_of(own: &CertifiedKey<KeyPair>) -> TlsAcceptor {
        listener_tls(own.cert.der().to_vec(), own.signing_key.serialize_der()).unwrap()
    }

    /// Anybody can read the certificate off the port and show it himself.
    pub fn thief_of(own: &CertifiedKey<KeyPair>) -> TlsAcceptor {
        let key = PrivatePkcs8KeyDer::from(certified().signing_key.serialize_der()).into();
        let key = aws_lc_rs::sign::any_supported_type(&key).unwrap();
        let stolen = SigningCertificate::new(vec![own.cert.der().clone()], key);
        let provider = Arc::new(aws_lc_rs::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(SingleCertAndKey::from(stolen)));
        config.alpn_protocols = vec![ALPN.to_vec()];
        TlsAcceptor::from(Arc::new(config))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::net::Ipv4Addr;

    use rcgen::{CertifiedKey, KeyPair};
    use serde_json::{from_str, to_string};
    use test_case::test_case;
    use tokio::io::duplex;
    #[cfg(target_os = "linux")]
    use tokio::net::TcpListener;

    use super::testing::{certified, owner_of, thief_of};
    use super::*;

    const TOKEN: Token = [7; 16];
    const FINGERPRINT: Sha256Sum = [255; 32];
    const ENCODED: &str = "BwcHBwcHBwcHBwcHBwcHB___________________________________________";
    const NOT_READ: &str = "a whole secret was not read";
    const NOT_REFUSED: &str = "a listener without the right key was taken";
    const NOT_TLS: &str = "the refusal is not one of TLS";
    const BUFFER: usize = 64 * 1024;
    #[cfg(target_os = "linux")]
    const A_MINUTE: Duration = Duration::from_secs(60);

    #[test_case(ENCODED ; "as_it_was_shown")]
    #[test_case(&format!(" {ENCODED}\n") ; "as_it_was_pasted")]
    fn a_secret_is_read_as_it_was_written(text: &str) {
        let secret = Secret {
            token: TOKEN,
            fingerprint: FINGERPRINT,
        };
        assert_eq!(secret.encode(), ENCODED);

        let read = Secret::decode(text).expect(NOT_READ);

        assert_eq!(read.token, TOKEN);
        assert_eq!(read.fingerprint, FINGERPRINT);
    }

    #[test_case("" ; "nothing")]
    #[test_case(&ENCODED[..60] ; "cut_short")]
    #[test_case(&format!("{ENCODED}BwcH") ; "too_long")]
    #[test_case(&ENCODED.replace('_', "/") ; "another_alphabet")]
    fn half_a_secret_is_none(text: &str) {
        assert!(Secret::decode(text).is_none());
    }
    /// Two makis of different age may meet here.
    #[test]
    fn the_first_lines_stay_as_they_are() {
        let hello = Hello {
            token: "t".into(),
            folder: "src/app".into(),
            redial: false,
        };
        let line = r#"{"token":"t","folder":"src/app","redial":false}"#;
        assert_eq!(to_string(&hello).unwrap(), line);
        for (answer, line) in [
            (Answer::Ok("slow".into()), r#"{"ok":"slow"}"#),
            (Answer::Refused(Refusal::Secret), r#"{"refused":"secret"}"#),
            (Answer::Failed("no".into()), r#"{"failed":"no"}"#),
        ] {
            assert_eq!(to_string(&answer).unwrap(), line);
            assert_eq!(from_str::<Answer>(line).unwrap(), answer);
        }
    }

    /// Why a client that pinned `pinned` hangs up on `listener`.
    async fn refusal(pinned: &CertifiedKey<KeyPair>, listener: TlsAcceptor) -> TlsError {
        let config = client_tls(sum(pinned.cert.der())).unwrap();
        let (near, far) = duplex(BUFFER);
        let (connected, _) = tokio::join!(connect(config, near), listener.accept(far));
        let refused = connected.err().expect(NOT_REFUSED);
        let refused = refused.get_ref().and_then(|error| error.downcast_ref());
        TlsError::clone(refused.expect(NOT_TLS))
    }

    #[tokio::test]
    async fn another_certificate_is_refused() {
        let refused = refusal(&certified(), owner_of(&certified())).await;

        let expected = CertificateError::ApplicationVerificationFailure;
        assert_eq!(refused, TlsError::from(expected));
    }

    #[tokio::test]
    async fn the_right_certificate_without_its_key_is_refused() {
        let own = certified();

        let refused = refusal(&own, thief_of(&own)).await;

        assert_eq!(refused, TlsError::from(CertificateError::BadSignature));
    }

    /// Else a client that vanished with data under way would hold its host up for long.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn data_nobody_acknowledges_ends_the_connection_within_a_minute() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stream = TcpStream::connect(address).await.unwrap();

        keep_alive(&stream).unwrap();

        let limit = SockRef::from(&stream).tcp_user_timeout().unwrap();
        assert_eq!(limit, Some(A_MINUTE));
    }
}
