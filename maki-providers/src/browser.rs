//! Opening a URL in the browser on the machine maki runs on.

use url::Url;

pub const LOGIN_START_PATH: &str = "/maki/login";
pub const LOGIN_PAGE_HINT: &str =
    "If your browser opens a page that does not load, open the URL above instead.";
const STATE_PARAM: &str = "state";

// webbrowser runs these in the foreground on maki's terminal. Its list is
// private, so keep the same names here.
const TEXT_BROWSERS: [&str; 9] = [
    "lynx", "links", "links2", "elinks", "w3m", "eww", "netrik", "retawq", "curl",
];

/// Opens `url` in the user's browser, honoring `$BROWSER` where the platform
/// supports it. The launcher runs on the current thread, so callers on an
/// async thread use the blocking pool. Callers that own the terminal tear it
/// down when [`browser_env_uses_tty`] is true.
pub fn open_url(url: &str) -> Result<(), String> {
    webbrowser::open(url).map_err(|e| e.to_string())
}

/// The loopback page to open instead of `authorize_url`. It redirects there, so a forward that only carries
/// localhost links (`rex open`, `ssh -L`) also carries the callback port.
///
/// Not on WSL, where Windows may not reach a port that was just bound.
pub fn login_start_url(redirect_uri: &str, state: &str, authorize_url: &str) -> String {
    if is_wsl() {
        return authorize_url.to_owned();
    }
    start_page_url(redirect_uri, state).unwrap_or_else(|| authorize_url.to_owned())
}

pub(crate) fn is_wsl() -> bool {
    ["WSL_DISTRO_NAME", "WSL_INTEROP"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

/// None for https, where the page would open on a warning about maki's
/// self-signed certificate.
fn start_page_url(redirect_uri: &str, state: &str) -> Option<String> {
    let mut url = Url::parse(redirect_uri)
        .ok()
        .filter(|url| url.scheme() == "http")?;
    url.set_path(LOGIN_START_PATH);
    url.query_pairs_mut()
        .clear()
        .append_pair(STATE_PARAM, state);
    Some(url.into())
}

pub fn login_redirect_response(authorize_url: &str) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nlocation: {authorize_url}\r\ncache-control: no-store\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    )
}

/// Whether `$BROWSER` picks a browser that draws on the terminal. Like
/// webbrowser, only the first entry found on PATH decides.
pub fn browser_env_uses_tty() -> bool {
    // webbrowser only reads $BROWSER on Unix other than macOS. Reading it
    // elsewhere would suppress a browser the crate still opens.
    cfg!(all(unix, not(target_os = "macos")))
        && std::env::var("BROWSER").is_ok_and(|browser| tty_browser(&browser))
}

fn tty_browser(browser: &str) -> bool {
    tty_browser_with(browser, program_on_path)
}

fn tty_browser_with(browser: &str, on_path: impl Fn(&str) -> bool) -> bool {
    browser
        .split(':')
        .filter_map(|entry| entry.split_whitespace().next())
        .find(|program| on_path(program))
        .is_some_and(|program| {
            let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
            TEXT_BROWSERS.contains(&name)
        })
}

fn program_on_path(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') {
        return std::path::Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|dirs| std::env::split_paths(&dirs).any(|dir| dir.join(program).is_file()))
}

#[cfg(test)]
mod tests {
    use super::{start_page_url, tty_browser_with};
    use test_case::test_case;

    const STATE: &str = "s/1";

    #[test_case("http://127.0.0.1:19876/mcp/oauth/callback", Some("http://127.0.0.1:19876/maki/login?state=s%2F1") ; "ipv4")]
    #[test_case("http://localhost:1455/cb?x=1",              Some("http://localhost:1455/maki/login?state=s%2F1")  ; "replaces_query")]
    #[test_case("https://localhost:1455/cb",                 None                                                  ; "https")]
    #[test_case("not a url",                                 None                                                  ; "unparsable")]
    fn start_page_keeps_the_redirect_origin(redirect_uri: &str, expected: Option<&str>) {
        assert_eq!(start_page_url(redirect_uri, STATE).as_deref(), expected);
    }

    #[test_case("lynx", true ; "plain")]
    #[test_case("/usr/bin/w3m -child", true ; "path_with_args")]
    #[test_case("helper.sh:elinks", true ; "colon_list")]
    #[test_case("firefox:lynx", false ; "gui_first_with_tty_fallback")]
    #[test_case("firefox --new-window %s", false ; "gui")]
    #[test_case("", false ; "empty")]
    fn a_terminal_browser_in_browser_is_detected(browser: &str, expected: bool) {
        assert_eq!(tty_browser_with(browser, |p| p != "helper.sh"), expected);
    }
}
