use std::sync::Arc;
use std::time::Duration;

use maki_providers::browser::{LOGIN_START_PATH, login_redirect_response};
use rcgen::{CertifiedKey, KeyPair};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tracing::debug;

use crate::mcp::config::CallbackScheme;

const PREFERRED_PORT: u16 = 19876;
const MAX_HEADER_SIZE: usize = 8192;
/// Connections are served one at a time, so a browser preconnect that never
/// sends a request must not block the real redirect queued behind it.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
const CALLBACK_PATH: &str = "/mcp/oauth/callback";
const SUCCESS_HTML: &str =
    "<html><body><h1>Authentication successful</h1><p>You can close this tab.</p></body></html>";
const ERROR_HTML: &str =
    "<html><body><h1>Authentication failed</h1><p>Please try again.</p></body></html>";

#[derive(Debug)]
pub struct CallbackResult {
    pub code: String,
    /// RFC 9207 `iss`, which the token exchange checks against the auth server.
    pub issuer: Option<String>,
}

const DEFAULT_HOSTNAME: &str = "127.0.0.1";

pub struct CallbackServer {
    pub port: u16,
    hostname: String,
    path: String,
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
}

impl CallbackServer {
    /// `port` pins the loopback listener so the redirect URI can be
    /// pre-registered with the authorization server. Without it, fall back to
    /// `PREFERRED_PORT`, then to any free port. `path`/`hostname` override the
    /// advertised redirect URI; binding stays on 127.0.0.1, which `localhost`
    /// (and 127.0.0.1 itself) resolves to. `Https` terminates TLS with a
    /// self-signed certificate made fresh for this login.
    pub async fn bind(
        port: Option<u16>,
        path: Option<&str>,
        hostname: Option<&str>,
        scheme: CallbackScheme,
    ) -> Result<Self, String> {
        let hostname = hostname.unwrap_or(DEFAULT_HOSTNAME);
        let tls = match scheme {
            CallbackScheme::Http => None,
            CallbackScheme::Https => Some(tls_acceptor(self_signed(hostname)?)?),
        };
        Self::bind_with(port, path, hostname, tls).await
    }

    async fn bind_with(
        port: Option<u16>,
        path: Option<&str>,
        hostname: &str,
        tls: Option<TlsAcceptor>,
    ) -> Result<Self, String> {
        let requested = port.unwrap_or(PREFERRED_PORT);
        let listener = match TcpListener::bind(("127.0.0.1", requested)).await {
            Ok(l) => l,
            Err(_) if port.is_none() => TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| format!("failed to bind callback server: {e}"))?,
            Err(e) => return Err(format!("failed to bind callback port {requested}: {e}")),
        };
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        Ok(Self {
            port,
            hostname: hostname.to_string(),
            path: path.unwrap_or(CALLBACK_PATH).to_string(),
            listener,
            tls,
        })
    }

    pub fn redirect_uri(&self) -> String {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        format!("{scheme}://{}:{}{}", self.hostname, self.port, self.path)
    }

    /// Also serves [`LOGIN_START_PATH`], which redirects to `authorize_url`.
    pub async fn wait_for_callback(
        self,
        expected_state: &str,
        authorize_url: &str,
    ) -> Result<CallbackResult, String> {
        loop {
            let (tcp, _) = self
                .listener
                .accept()
                .await
                .map_err(|e| format!("accept failed: {e}"))?;

            let served = self.serve(tcp, expected_state, authorize_url);
            match timeout(CONNECTION_TIMEOUT, served).await {
                Ok(Some(result)) => return result,
                Ok(None) => {}
                Err(_) => debug!("callback connection timed out"),
            }
        }
    }

    /// `None` means this connection was not the awaited redirect; keep listening.
    async fn serve(
        &self,
        tcp: TcpStream,
        expected_state: &str,
        authorize_url: &str,
    ) -> Option<Result<CallbackResult, String>> {
        match &self.tls {
            None => self.handle(tcp, expected_state, authorize_url).await,
            // Browsers drop the first handshake to show the certificate
            // warning, then reconnect once the user proceeds.
            Some(acceptor) => {
                let stream = acceptor
                    .accept(tcp)
                    .await
                    .inspect_err(|e| debug!(error = %e, "callback TLS handshake failed"))
                    .ok()?;
                self.handle(stream, expected_state, authorize_url).await
            }
        }
    }

    async fn handle<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        mut stream: S,
        expected_state: &str,
        authorize_url: &str,
    ) -> Option<Result<CallbackResult, String>> {
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        loop {
            let n = stream
                .read(&mut tmp)
                .await
                .inspect_err(|e| debug!(error = %e, "callback read failed"))
                .ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() >= MAX_HEADER_SIZE || buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buf);

        let line = request.lines().next()?;
        let path = line.split_whitespace().nth(1).unwrap_or("");

        let (route, query) = path.split_once('?').unwrap_or((path, ""));
        let login_start = route == LOGIN_START_PATH;
        if !login_start && !path.starts_with(self.path.as_str()) {
            let _ = respond(&mut stream, 404, "Not Found").await;
            return None;
        }

        let params = parse_query(query);

        // RFC 6749 4.1.2.1: error redirects carry `state` too. Gating
        // everything on it keeps any local webpage from aborting a
        // pending flow through the predictable loopback port.
        let state = params.iter().find(|(k, _)| k == "state");
        if state.map(|(_, v)| v.as_str()) != Some(expected_state) {
            let _ = respond(&mut stream, 403, "State mismatch").await;
            return None;
        }

        if login_start {
            let response = login_redirect_response(authorize_url);
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
            return None;
        }

        if let Some(error) = params.iter().find(|(k, _)| k == "error") {
            let desc = params
                .iter()
                .find(|(k, _)| k == "error_description")
                .map(|(_, v)| v.as_str())
                .unwrap_or(&error.1);
            let _ = respond(&mut stream, 400, ERROR_HTML).await;
            return Some(Err(format!("OAuth error: {desc}")));
        }

        let Some(code) = params
            .iter()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.clone())
        else {
            let _ = respond(&mut stream, 400, "Missing code").await;
            return None;
        };

        let issuer = params
            .iter()
            .find(|(k, _)| k == "iss")
            .map(|(_, v)| v.clone());

        let _ = respond(&mut stream, 200, SUCCESS_HTML).await;
        Some(Ok(CallbackResult { code, issuer }))
    }
}

fn self_signed(hostname: &str) -> Result<CertifiedKey<KeyPair>, String> {
    rcgen::generate_simple_self_signed(vec![hostname.to_string()])
        .map_err(|e| format!("failed to generate callback certificate: {e}"))
}

fn tls_acceptor(certified: CertifiedKey<KeyPair>) -> Result<TlsAcceptor, String> {
    let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()).into();
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .and_then(|b| {
            b.with_no_client_auth()
                .with_single_cert(vec![certified.cert.into()], key)
        })
        .map_err(|e| format!("failed to configure callback TLS: {e}"))?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub(crate) fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((url_decode(k), url_decode(v)))
        })
        .collect()
}

fn url_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let mut iter = s.bytes();
    while let Some(b) = iter.next() {
        match b {
            b'+' => bytes.push(b' '),
            b'%' => {
                let h = iter.next().unwrap_or(b'0');
                let l = iter.next().unwrap_or(b'0');
                bytes.push((hex_val(h) << 4) | hex_val(l));
            }
            _ => bytes.push(b),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

async fn respond<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    body: &str,
) -> Result<(), std::io::Error> {
    let status_text = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use test_case::test_case;
    use tokio_rustls::TlsConnector;
    use tokio_rustls::rustls::pki_types::ServerName;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    use super::*;

    const TEST_HOSTNAME: &str = "localhost";
    const TEST_STATE: &str = "test-state";
    const TEST_CODE: &str = "auth-code";
    const TEST_ISSUER: &str = "https://auth.example.com";
    const TEST_AUTHORIZE_URL: &str = "https://auth.example.com/authorize?state=test-state";
    const OTHER_STATE: &str = "other-state";
    const REDIRECT_STATUS: &str = "HTTP/1.1 302";
    const FORBIDDEN_STATUS: &str = "HTTP/1.1 403";
    const LOCATION_HEADER: &str = "location";

    fn redirect_request_target(path: &str) -> String {
        format!("{path}?code={TEST_CODE}&state={TEST_STATE}&iss={TEST_ISSUER}")
    }

    fn redirect_request(path: &str) -> String {
        format!(
            "GET {} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            redirect_request_target(path)
        )
    }

    #[test_case("code=abc&state=xyz", &[("code", "abc"), ("state", "xyz")] ; "basic_params")]
    #[test_case("msg=hello%20world&foo=bar%2Bbaz", &[("msg", "hello world"), ("foo", "bar+baz")] ; "percent_encoded")]
    #[test_case("name=%C3%A9", &[("name", "\u{e9}")] ; "multibyte_utf8")]
    #[test_case("", &[] ; "empty_string")]
    fn parse_query_params(input: &str, expected: &[(&str, &str)]) {
        let params = parse_query(input);
        assert_eq!(params.len(), expected.len());
        for (got, want) in params.iter().zip(expected) {
            assert_eq!(got.0, want.0);
            assert_eq!(got.1, want.1);
        }
    }

    #[test_case(None ; "default_path")]
    #[test_case(Some("/callback") ; "custom_path")]
    #[tokio::test]
    async fn callback_receives_code(path: Option<&str>) {
        let server = CallbackServer::bind(None, path, None, CallbackScheme::Http)
            .await
            .unwrap();
        let port = server.port;
        let handle = tokio::spawn(async move {
            server
                .wait_for_callback(TEST_STATE, TEST_AUTHORIZE_URL)
                .await
        });

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = redirect_request(path.unwrap_or(CALLBACK_PATH));
        stream.write_all(req.as_bytes()).await.unwrap();

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.code, TEST_CODE);
        assert_eq!(result.issuer.as_deref(), Some(TEST_ISSUER));
    }

    async fn get(port: u16, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    fn header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
        response
            .lines()
            .find_map(|line| line.split_once(": ").filter(|(key, _)| *key == name))
            .map(|(_, value)| value)
    }

    #[test_case(TEST_STATE,  REDIRECT_STATUS,  Some(TEST_AUTHORIZE_URL) ; "matching_state")]
    #[test_case(OTHER_STATE, FORBIDDEN_STATUS, None                      ; "other_state")]
    #[tokio::test]
    async fn login_start_redirects_then_the_callback_still_lands(
        state: &str,
        status: &str,
        location: Option<&str>,
    ) {
        let server = CallbackServer::bind(None, None, None, CallbackScheme::Http)
            .await
            .unwrap();
        let port = server.port;
        let handle = tokio::spawn(async move {
            server
                .wait_for_callback(TEST_STATE, TEST_AUTHORIZE_URL)
                .await
        });

        let response = get(port, &format!("{LOGIN_START_PATH}?state={state}")).await;
        assert!(response.starts_with(status));
        assert_eq!(header(&response, LOCATION_HEADER), location);

        get(port, &redirect_request_target(CALLBACK_PATH)).await;
        assert_eq!(handle.await.unwrap().unwrap().code, TEST_CODE);
    }

    #[test_case(None, None, CallbackScheme::Http, "http://127.0.0.1" ; "defaults")]
    #[test_case(Some("/callback"), Some("localhost"), CallbackScheme::Http, "http://localhost" ; "custom")]
    #[test_case(None, Some("localhost"), CallbackScheme::Https, "https://localhost" ; "https")]
    #[tokio::test]
    async fn redirect_uri_reflects_config(
        path: Option<&str>,
        hostname: Option<&str>,
        scheme: CallbackScheme,
        origin: &str,
    ) {
        let server = CallbackServer::bind(None, path, hostname, scheme)
            .await
            .unwrap();
        assert_eq!(
            server.redirect_uri(),
            format!("{origin}:{}{}", server.port, path.unwrap_or(CALLBACK_PATH))
        );
    }

    #[tokio::test]
    async fn bind_pins_requested_port() {
        let probe = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let server = CallbackServer::bind(Some(port), None, None, CallbackScheme::Http)
            .await
            .unwrap();
        assert_eq!(server.port, port);
    }

    #[tokio::test]
    async fn bind_pinned_port_in_use_is_error() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let err = CallbackServer::bind(Some(port), None, None, CallbackScheme::Http)
            .await
            .err()
            .unwrap();
        assert!(err.contains("failed to bind callback port"));
    }

    #[tokio::test]
    async fn https_callback_survives_dropped_connections() {
        let certified = self_signed(TEST_HOSTNAME).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(certified.cert.der().clone()).unwrap();
        let tls = tls_acceptor(certified).unwrap();
        let server = CallbackServer::bind_with(None, None, TEST_HOSTNAME, Some(tls))
            .await
            .unwrap();
        let port = server.port;
        let handle = tokio::spawn(async move {
            server
                .wait_for_callback(TEST_STATE, TEST_AUTHORIZE_URL)
                .await
        });

        let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = &TlsConnector::from(Arc::new(config));
        let connect = || async move {
            let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let name = ServerName::try_from(TEST_HOSTNAME).unwrap();
            connector.connect(name, tcp).await.unwrap()
        };

        // What a browser does before the real redirect: abandon a
        // handshake to show its warning, then leave a preconnect idle.
        drop(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        drop(connect().await);

        let mut stream = connect().await;
        let req = redirect_request(CALLBACK_PATH);
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        assert_eq!(handle.await.unwrap().unwrap().code, TEST_CODE);
    }
}
