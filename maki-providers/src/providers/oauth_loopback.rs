use std::env;
use std::future::{pending, poll_fn};
use std::io::{self, IsTerminal};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener as StdListener};
use std::task::Poll;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::future::BoxFuture;
use maki_storage::stdin;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, timeout_at};
use tracing::warn;

use super::client_builder;
use crate::AgentError;
use crate::browser::{
    LOGIN_PAGE_HINT, LOGIN_START_PATH, browser_env_uses_tty, is_wsl, login_redirect_response,
    open_url,
};

/// The budget for the whole head, so a peer trickling a byte at a time cannot
/// hold up the login.
const REQUEST_HEAD_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_CHUNK: usize = 1024;
const MAX_REQUEST_SIZE: usize = 8192;
const HEADER_TERMINATOR: &[u8] = b"\r\n\r\n";
const TOKEN_BYTES: usize = 32;
const MIN_RAW_CODE_LEN: usize = 20;

const SUCCESS_HTML: &str =
    "<html><body><h1>Authentication successful</h1><p>You can close this tab.</p></body></html>";
const FAILURE_HTML: &str =
    "<html><body><h1>Authentication failed</h1><p>Return to Maki and try again.</p></body></html>";
const NOT_FOUND_HTML: &str = "<html><body><h1>Not found</h1></body></html>";

const STATE_MISMATCH: &str = "OAuth authorization failed: state mismatch";
const CALLBACK_TIMEOUT_MSG: &str = "timed out waiting for the OAuth callback";
const RAW_CODE_MSG: &str = "raw authorization codes are not accepted; paste the complete redirect URL containing both code and state";
const EMPTY_PASTE_MSG: &str = "empty OAuth callback";
const INCOMPLETE_PASTE_MSG: &str =
    "ignored pasted OAuth input because it was not a complete redirect URL";
const INVALID_METHOD_MSG: &str = "invalid login method";
const SLOW_REQUEST_MSG: &str = "OAuth callback request head arrived too slowly";
const PASTE_HINT: &str =
    "If the redirect cannot reach this process, paste the complete redirect URL below.";

pub(crate) fn side_client(timeout: Duration) -> Result<Client, AgentError> {
    client_builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .map_err(|e| AgentError::Config {
            message: format!("http client: {e}"),
        })
}

#[derive(Clone, Copy)]
enum Status {
    Ok,
    BadRequest,
    Forbidden,
    NotFound,
}

impl Status {
    fn line(self) -> &'static str {
        match self {
            Self::Ok => "200 OK",
            Self::BadRequest => "400 Bad Request",
            Self::Forbidden => "403 Forbidden",
            Self::NotFound => "404 Not Found",
        }
    }
}

#[derive(Debug)]
pub(crate) struct CallbackResult {
    pub code: Option<String>,
    pub error: Option<String>,
}

/// Loopback redirect server for the OAuth authorization code flow.
pub(crate) struct Loopback {
    /// Preferred port. Providers that register a fixed redirect URI must get this one.
    pub port: u16,
    /// Retry on an ephemeral port when `port` is taken. Only safe when the provider
    /// accepts any loopback port in the redirect URI.
    pub fallback_to_ephemeral: bool,
    pub path: &'static str,
    pub timeout: Duration,
    /// Also accept the redirect URL the user pastes, for when the browser runs elsewhere.
    pub paste_fallback: bool,
}

/// Where the person logging in sits, which decides how a provider reaches
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginSite {
    /// `maki auth login` at this machine's terminal, which picks the method.
    Terminal,
    /// A client on this machine with no terminal to ask on, like the TUI.
    Local,
    /// A client on another machine, whose browser cannot reach this
    /// machine's loopback (decision 9).
    Remote,
}

/// Where a login sends the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginPage {
    pub url: String,
    /// The page of the loopback server that redirects to `url`, see
    /// [`login_start_url`](crate::browser::login_start_url). The one to open when the redirect has to reach
    /// this machine.
    pub start: Option<String>,
    /// The code a device flow has the user enter on the page.
    pub code: Option<String>,
    /// The login also takes the redirect URL pasted, for a redirect that
    /// cannot reach this machine.
    pub paste: bool,
}

/// How a login reaches the person running it.
pub trait LoginUi: Send + Sync {
    fn site(&self) -> LoginSite;
    fn show(&self, page: LoginPage);
    /// Progress, for someone at a terminal.
    fn say(&self, text: &str);
    /// The next line the user pasted, `None` once nothing more can come.
    fn paste(&self) -> BoxFuture<'_, Option<String>>;
}

/// `maki auth login`: prints the page, opens a browser flow's page, and
/// reads pastes from stdin.
pub struct TerminalUi;

impl LoginUi for TerminalUi {
    fn site(&self) -> LoginSite {
        LoginSite::Terminal
    }

    fn show(&self, page: LoginPage) {
        println!("Open this URL in your browser:\n\n  {}\n", page.url);
        match &page.code {
            Some(code) => println!("Enter code: {code}\n"),
            // A text browser blocks until it exits, while the start page is only
            // served afterwards.
            None if page.start.is_some() && browser_env_uses_tty() => {}
            None => match open_url(page.start.as_ref().unwrap_or(&page.url)) {
                Ok(()) if page.start.is_some() => println!("{LOGIN_PAGE_HINT}"),
                Ok(()) => {}
                Err(e) => warn!(error = %e, "failed to open browser"),
            },
        }
        if page.paste {
            println!("{PASTE_HINT}");
        }
    }

    fn say(&self, text: &str) {
        println!("{text}");
    }

    fn paste(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async {
            while let Ok(Some(line)) = stdin::read_line().await {
                let pasted = line.trim();
                if !pasted.is_empty() {
                    return Some(pasted.to_owned());
                }
            }
            None
        })
    }
}

pub(crate) struct Server {
    listeners: Vec<TcpListener>,
    port: u16,
    config: Loopback,
}

impl Loopback {
    /// Needs a runtime, which registers the listeners with its reactor.
    pub(crate) fn bind(self) -> Result<Server, AgentError> {
        let bound = bind_localhost(self.port).or_else(|e| {
            if self.fallback_to_ephemeral {
                bind_localhost(0)
            } else {
                Err(e)
            }
        });
        let (listeners, port) = bound.map_err(|e| AgentError::Config {
            message: format!(
                "OAuth callback could not listen on port {} ({e}); another login may already be running, otherwise pick device login",
                self.port
            ),
        })?;
        let listeners = listeners
            .into_iter()
            .map(TcpListener::from_std)
            .collect::<io::Result<Vec<_>>>()
            .map_err(|e| AgentError::Config {
                message: format!("OAuth callback listener: {e}"),
            })?;
        Ok(Server {
            listeners,
            port,
            config: self,
        })
    }
}

impl Server {
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// A pasted redirect URL wins over a connection that arrives in the same
    /// moment, since the user typed it on purpose. Also serves
    /// [`LOGIN_START_PATH`], which redirects to `authorize_url`.
    pub(crate) async fn wait(
        &self,
        expected_state: &str,
        authorize_url: &str,
        ui: &dyn LoginUi,
    ) -> Result<CallbackResult, AgentError> {
        let callback = async {
            loop {
                tokio::select! {
                    biased;
                    Some(pasted) = next_paste(self.config.paste_fallback, ui) => {
                        return parse_callback_input(&pasted, expected_state);
                    }
                    accepted = accept_any(&self.listeners) => {
                        let stream = accepted.map_err(|e| AgentError::Config {
                            message: format!("OAuth callback: {e}"),
                        })?;
                        if let Some(result) = self.serve(stream, expected_state, authorize_url).await {
                            return Ok(result);
                        }
                    }
                }
            }
        };
        timeout(self.config.timeout, callback)
            .await
            .unwrap_or_else(|_| {
                Err(AgentError::Config {
                    message: CALLBACK_TIMEOUT_MSG.into(),
                })
            })
    }

    /// `None` keeps waiting: a stale tab or a stray request must not end the login.
    async fn serve(
        &self,
        mut stream: TcpStream,
        expected_state: &str,
        authorize_url: &str,
    ) -> Option<CallbackResult> {
        let head = read_request_head(&mut stream, Instant::now() + REQUEST_HEAD_TIMEOUT)
            .await
            .ok()?;
        let head = String::from_utf8_lossy(&head);
        let target = head.split_whitespace().nth(1)?;

        let path = request_path(target);
        if path == LOGIN_START_PATH {
            let _ = match parse_callback_target(target, expected_state) {
                Ok(_) => {
                    let response = login_redirect_response(authorize_url);
                    stream.write_all(response.as_bytes()).await
                }
                Err(_) => write_http(&mut stream, Status::Forbidden, FAILURE_HTML).await,
            };
            return None;
        }

        if path != self.config.path {
            let _ = write_http(&mut stream, Status::NotFound, NOT_FOUND_HTML).await;
            return None;
        }

        match parse_callback_target(target, expected_state) {
            Ok(result) => {
                let complete = result.error.is_none() && result.code.is_some();
                let status = if complete {
                    Status::Ok
                } else {
                    Status::BadRequest
                };
                let body = if complete { SUCCESS_HTML } else { FAILURE_HTML };
                let _ = write_http(&mut stream, status, body).await;
                Some(result)
            }
            Err(_) => {
                let _ = write_http(&mut stream, Status::Forbidden, FAILURE_HTML).await;
                None
            }
        }
    }
}

/// The first connection on any of the listeners.
async fn accept_any(listeners: &[TcpListener]) -> io::Result<TcpStream> {
    poll_fn(|cx| {
        for listener in listeners {
            if let Poll::Ready(accepted) = listener.poll_accept(cx) {
                return Poll::Ready(accepted.map(|(stream, _)| stream));
            }
        }
        Poll::Pending
    })
    .await
}

/// Without the paste fallback it never answers.
async fn next_paste(paste_fallback: bool, ui: &dyn LoginUi) -> Option<String> {
    if !paste_fallback {
        return pending().await;
    }
    ui.paste().await
}

/// Browsers resolve `localhost` to either stack, so both have to answer.
fn bind_localhost(port: u16) -> io::Result<(Vec<StdListener>, u16)> {
    let v4 = StdListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let bound = v4.local_addr()?.port();
    let mut listeners = vec![v4];

    match StdListener::bind((Ipv6Addr::LOCALHOST, bound)) {
        Ok(v6) => listeners.push(v6),
        // Another process owns the v6 half of the port we were told to use, so a browser
        // resolving `localhost` to ::1 would hand our code to them and we would hang.
        Err(e) if e.kind() == io::ErrorKind::AddrInUse && port != 0 => return Err(e),
        // ipv6 can be disabled outright, then v4 is all there is.
        Err(_) => {}
    }

    for listener in &listeners {
        listener.set_nonblocking(true)?;
    }
    Ok((listeners, bound))
}

/// The deadline is checked between reads as well as awaited, so a peer that
/// never stalls but never finishes is cut off too.
async fn read_request_head(
    stream: &mut (impl AsyncRead + Unpin),
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    let slow = || io::Error::new(io::ErrorKind::TimedOut, SLOW_REQUEST_MSG);
    let read = async {
        let mut request = Vec::with_capacity(READ_CHUNK);
        let mut buffer = [0u8; READ_CHUNK];
        while request.len() < MAX_REQUEST_SIZE {
            if Instant::now() >= deadline {
                return Err(slow());
            }
            let size = stream.read(&mut buffer).await?;
            if size == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..size]);
            if request
                .windows(HEADER_TERMINATOR.len())
                .any(|bytes| bytes == HEADER_TERMINATOR)
            {
                break;
            }
        }
        Ok(request)
    };
    timeout_at(deadline.into(), read)
        .await
        .unwrap_or_else(|_| Err(slow()))
}

async fn write_http(
    stream: &mut (impl AsyncWrite + Unpin),
    status: Status,
    body: &str,
) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 {}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        status.line(),
        body.len(),
    );
    stream.write_all(response.as_bytes()).await
}

fn request_path(target: &str) -> &str {
    target.split_once('?').map_or(target, |(path, _)| path)
}

fn parse_callback_target(target: &str, expected_state: &str) -> Result<CallbackResult, AgentError> {
    parse_callback_query(
        target.split_once('?').map_or("", |(_, query)| query),
        expected_state,
    )
}

fn parse_callback_input(input: &str, expected_state: &str) -> Result<CallbackResult, AgentError> {
    let value = input.trim();
    if value.is_empty() {
        return Err(AgentError::Config {
            message: EMPTY_PASTE_MSG.into(),
        });
    }
    if value.len() >= MIN_RAW_CODE_LEN
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(AgentError::Config {
            message: RAW_CODE_MSG.into(),
        });
    }
    let query = match value.split_once('?') {
        Some((_, query)) => query,
        None if value.contains('=') => value,
        None => {
            return Err(AgentError::Config {
                message: INCOMPLETE_PASTE_MSG.into(),
            });
        }
    };
    parse_callback_query(query, expected_state)
}

fn parse_callback_query(query: &str, expected_state: &str) -> Result<CallbackResult, AgentError> {
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error_description" => error = Some(value.into_owned()),
            "error" if error.is_none() => error = Some(value.into_owned()),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(AgentError::Config {
            message: STATE_MISMATCH.into(),
        });
    }
    Ok(CallbackResult { code, error })
}

pub(crate) fn pkce_pair() -> Result<(String, String), AgentError> {
    let verifier = random_token()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}

pub(crate) fn random_token() -> Result<String, AgentError> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|e| AgentError::Config {
        message: format!("CSPRNG unavailable: {e}"),
    })?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginMethod {
    Browser,
    Device,
}

/// Browser login needs a browser on this machine and a reachable loopback port.
fn prefer_device() -> bool {
    browser_elsewhere() || !io::stdin().is_terminal()
}

/// This process is reached from another machine, or runs in a container,
/// so the user's browser likely cannot reach its loopback.
fn browser_elsewhere() -> bool {
    env::var_os("SSH_CONNECTION").is_some()
        || env::var_os("SSH_CLIENT").is_some()
        || env::var_os("SSH_TTY").is_some()
        || is_wsl()
        || env::var_os("container").is_some()
        || env::var_os("KUBERNETES_SERVICE_HOST").is_some()
        || env::var_os("CODESPACES").is_some()
        || env::var_os("REMOTE_CONTAINERS").is_some()
        || env::var_os("DEVCONTAINER").is_some()
}

/// The single gate for loopback callbacks (decision 9): a client on another
/// machine never gets one. Only the terminal is asked.
pub(crate) async fn select_login_method(
    provider: &str,
    site: LoginSite,
) -> Result<LoginMethod, AgentError> {
    match unasked_method(site, browser_elsewhere()) {
        Some(method) => Ok(method),
        None => ask_login_method(provider).await,
    }
}

/// `None` leaves the choice to the person at the terminal.
fn unasked_method(site: LoginSite, browser_elsewhere: bool) -> Option<LoginMethod> {
    match site {
        LoginSite::Remote => Some(LoginMethod::Device),
        LoginSite::Local if browser_elsewhere => Some(LoginMethod::Device),
        LoginSite::Local => Some(LoginMethod::Browser),
        LoginSite::Terminal => None,
    }
}

async fn ask_login_method(provider: &str) -> Result<LoginMethod, AgentError> {
    let default_device = prefer_device();
    println!("{provider} login method:");
    if default_device {
        println!("  1. Browser login");
        println!("  2. Device code login (recommended for this session)");
    } else {
        println!("  1. Browser login (default)");
        println!("  2. Device code login (remote/headless)");
    }
    match prompt("Select [1-2]: ").await?.as_str() {
        "" if default_device => Ok(LoginMethod::Device),
        "" | "1" | "browser" => Ok(LoginMethod::Browser),
        "2" | "device" => Ok(LoginMethod::Device),
        _ => Err(AgentError::Config {
            message: INVALID_METHOD_MSG.into(),
        }),
    }
}

pub(crate) async fn prompt(message: &str) -> Result<String, AgentError> {
    stdin::prompt(message)
        .await
        .map_err(|e| AgentError::Config {
            message: format!("prompt: {e}"),
        })
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read, Write as _};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::thread;

    use tokio::io::{AsyncRead, ReadBuf};

    use test_case::test_case;

    use super::{
        CallbackResult, Duration, Instant, LOGIN_START_PATH, LoginMethod, LoginSite, Loopback,
        RAW_CODE_MSG, SLOW_REQUEST_MSG, STATE_MISMATCH, TerminalUi, bind_localhost,
        parse_callback_input, parse_callback_query, parse_callback_target, pkce_pair,
        read_request_head, request_path, unasked_method,
    };

    #[test_case(LoginSite::Remote, false, Some(LoginMethod::Device) ; "remote_never_gets_a_loopback")]
    #[test_case(LoginSite::Remote, true, Some(LoginMethod::Device) ; "remote_over_ssh")]
    #[test_case(LoginSite::Local, false, Some(LoginMethod::Browser) ; "local_browser_reaches_the_loopback")]
    #[test_case(LoginSite::Local, true, Some(LoginMethod::Device) ; "local_client_of_a_machine_reached_over_ssh")]
    #[test_case(LoginSite::Terminal, false, None ; "terminal_asks")]
    fn login_method_follows_the_site(
        site: LoginSite,
        browser_elsewhere: bool,
        expected: Option<LoginMethod>,
    ) {
        assert_eq!(unasked_method(site, browser_elsewhere), expected);
    }

    /// A peer that keeps the connection alive but never ends the head.
    struct Trickle;

    impl AsyncRead for Trickle {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            buf.put_slice(b"x");
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_head_that_outlives_its_deadline_is_dropped() {
        let error = read_request_head(&mut Trickle, Instant::now())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert_eq!(error.to_string(), SLOW_REQUEST_MSG);
    }

    // RFC 7636 Appendix B: https://www.rfc-editor.org/rfc/rfc7636.html#appendix-B
    const RFC7636_CHALLENGE_LEN: usize = 43;
    const EXPECTED_STATE: &str = "expected";

    fn parse(target: &str) -> CallbackResult {
        parse_callback_target(target, EXPECTED_STATE).unwrap()
    }

    #[test]
    fn callback_requires_matching_state() {
        let error = parse_callback_target("/callback?code=abc&state=other", EXPECTED_STATE)
            .unwrap_err()
            .to_string();
        assert_eq!(error, STATE_MISMATCH);
    }

    #[test]
    fn callback_without_state_is_rejected() {
        let error = parse_callback_target("/callback?code=abc", EXPECTED_STATE)
            .unwrap_err()
            .to_string();
        assert_eq!(error, STATE_MISMATCH);
    }

    #[test]
    fn callback_decodes_code() {
        let result = parse("/callback?code=abc%2Fdef&state=expected");
        assert_eq!(result.code.as_deref(), Some("abc/def"));
        assert!(result.error.is_none());
    }

    #[test]
    fn error_description_wins_over_error() {
        let result =
            parse("/callback?error=access_denied&error_description=Login+cancelled&state=expected");
        assert_eq!(result.error.as_deref(), Some("Login cancelled"));

        let reordered =
            parse("/callback?error_description=Login+cancelled&error=access_denied&state=expected");
        assert_eq!(reordered.error.as_deref(), Some("Login cancelled"));
    }

    #[test]
    fn raw_authorization_codes_are_rejected() {
        let error = parse_callback_input("Abcdefghijklmnopqrstuvwxyz0123", EXPECTED_STATE)
            .unwrap_err()
            .to_string();
        assert_eq!(error, RAW_CODE_MSG);
    }

    #[test]
    fn pasted_redirect_url_is_accepted() {
        let result = parse_callback_input(
            "http://127.0.0.1:56121/callback?code=abc&state=expected",
            EXPECTED_STATE,
        )
        .unwrap();
        assert_eq!(result.code.as_deref(), Some("abc"));
    }

    #[test_case("/callback", "/callback" ; "bare_path")]
    #[test_case("/callback?code=abc", "/callback" ; "strips_query")]
    #[test_case("/favicon.ico", "/favicon.ico" ; "other_path")]
    fn request_path_strips_query(target: &str, expected: &str) {
        assert_eq!(request_path(target), expected);
    }

    #[test]
    fn pkce_challenge_is_url_safe_base64_sha256() {
        let (verifier, challenge) = pkce_pair().unwrap();
        assert_ne!(verifier, challenge);
        assert_eq!(challenge.len(), RFC7636_CHALLENGE_LEN);
        assert!(
            challenge
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn state_mismatch_is_checked_before_query_contents() {
        assert!(parse_callback_query("", EXPECTED_STATE).is_err());
    }

    const TEST_PATH: &str = "/callback";
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);
    const TEST_CODE: &str = "authorization-code";
    const TEST_AUTHORIZE_URL: &str = "https://auth.example.com/authorize?state=expected";
    const OTHER_STATE: &str = "other";
    const REDIRECT_STATUS: &str = "HTTP/1.1 302";
    const FORBIDDEN_STATUS: &str = "HTTP/1.1 403";
    const LOCATION_HEADER: &str = "location";

    fn get(port: u16, target: &str) -> std::io::Result<String> {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
        write!(stream, "GET {target} HTTP/1.1\r\nhost: localhost\r\n\r\n")?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }

    fn header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
        response
            .lines()
            .find_map(|line| line.split_once(": ").filter(|(key, _)| *key == name))
            .map(|(_, value)| value)
    }

    #[test_case(EXPECTED_STATE, REDIRECT_STATUS,  Some(TEST_AUTHORIZE_URL) ; "matching_state")]
    #[test_case(OTHER_STATE,    FORBIDDEN_STATUS, None                      ; "other_state")]
    #[tokio::test]
    async fn login_start_redirects_then_the_callback_still_lands(
        state: &'static str,
        status: &str,
        location: Option<&str>,
    ) {
        let server = Loopback {
            port: 0,
            fallback_to_ephemeral: false,
            path: TEST_PATH,
            timeout: TEST_TIMEOUT,
            paste_fallback: false,
        }
        .bind()
        .unwrap();
        let port = server.port();

        let browser = thread::spawn(move || {
            let start = get(port, &format!("{LOGIN_START_PATH}?state={state}"))?;
            get(
                port,
                &format!("{TEST_PATH}?code={TEST_CODE}&state={EXPECTED_STATE}"),
            )?;
            std::io::Result::Ok(start)
        });

        let result = server
            .wait(EXPECTED_STATE, TEST_AUTHORIZE_URL, &TerminalUi)
            .await
            .unwrap();
        let start = browser.join().unwrap().unwrap();
        assert!(start.starts_with(status));
        assert_eq!(header(&start, LOCATION_HEADER), location);
        assert_eq!(result.code.as_deref(), Some(TEST_CODE));
    }

    /// `None` when the host has no listener, which is a valid setup for ipv6.
    async fn callback_over(host: IpAddr) -> Option<CallbackResult> {
        let server = Loopback {
            port: 0,
            fallback_to_ephemeral: false,
            path: TEST_PATH,
            timeout: TEST_TIMEOUT,
            paste_fallback: false,
        }
        .bind()
        .unwrap();
        let port = server.port();
        server
            .listeners
            .iter()
            .find(|l| l.local_addr().is_ok_and(|addr| addr.ip() == host))?;

        let redirect = thread::spawn(move || {
            let mut stream = TcpStream::connect((host, port))?;
            write!(
                stream,
                "GET {TEST_PATH}?code={TEST_CODE}&state={EXPECTED_STATE} HTTP/1.1\r\nhost: localhost\r\n\r\n"
            )?;
            let mut response = String::new();
            stream.read_to_string(&mut response)?;
            std::io::Result::Ok(response)
        });

        let result = server
            .wait(EXPECTED_STATE, TEST_AUTHORIZE_URL, &TerminalUi)
            .await
            .unwrap();
        assert!(
            redirect
                .join()
                .unwrap()
                .unwrap()
                .starts_with("HTTP/1.1 200")
        );
        Some(result)
    }

    #[tokio::test]
    async fn serves_the_callback_over_ipv4() {
        let result = callback_over(Ipv4Addr::LOCALHOST.into()).await.unwrap();
        assert_eq!(result.code.as_deref(), Some(TEST_CODE));
    }

    /// `localhost` resolves to `::1` first on some systems, so the v6 socket has to answer too.
    #[tokio::test]
    async fn serves_the_callback_over_ipv6() {
        if let Some(result) = callback_over(Ipv6Addr::LOCALHOST.into()).await {
            assert_eq!(result.code.as_deref(), Some(TEST_CODE));
        }
    }

    #[test]
    fn ephemeral_bind_reports_the_real_port() {
        let (listeners, port) = bind_localhost(0).unwrap();
        assert_ne!(port, 0);
        for listener in &listeners {
            assert_eq!(listener.local_addr().unwrap().port(), port);
        }
    }

    #[test]
    fn a_taken_ipv6_half_fails_instead_of_hanging() {
        let Ok(squatter) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) else {
            return;
        };
        let port = squatter.local_addr().unwrap().port();
        assert!(bind_localhost(port).is_err());
    }
}
