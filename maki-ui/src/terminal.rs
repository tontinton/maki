use shell_words::split;
use std::env;
use std::io::{self, Write, stdout};
use std::panic;
use std::path::Path;
use std::process::{self, Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use color_eyre::Result;
use crossterm::Command;
use crossterm::ExecutableCommand;
use crossterm::clipboard::CopyToClipboard;
use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
#[cfg(not(windows))]
use crossterm::event::{DisableFocusChange, EnableFocusChange};
use crossterm::terminal::{
    self, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use maki_agent::CancelToken;
use maki_config::{AgentConfig, NotificationMethod};
use maki_lua::{CursorShape, CursorStyle, GRAMMAR_THREAD_NAME};
use maki_storage::id::MakiId;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui_image::picker::ProtocolType;
use sha2::{Digest, Sha256};
use tokio::process::Command as ProcessCommand;
use tokio::time::timeout;

use crate::backend::{Tui, Vs16SafeBackend};

const FALLBACK_NOTIFICATION_MESSAGE: &str = "Maki needs attention";
const NOTIFICATION_TITLE: &str = "Maki";
const BELL_SEQUENCE: &str = "\u{7}";
/// XTPUSHTITLE saves whatever title the shell left on the window, so the
/// matching XTPOPTITLE on exit or suspend hands it back and no plugin
/// title outlives the session. Terminals without a title stack ignore both.
const PUSH_WINDOW_TITLE_SEQUENCE: &str = "\u{1b}[22;2t";
const POP_WINDOW_TITLE_SEQUENCE: &str = "\u{1b}[23;2t";
/// Raw mode is already on when the tmux query runs, so a wedged tmux server
/// must not be able to hang startup with Ctrl-C disabled.
const TMUX_QUERY_TIMEOUT: Duration = Duration::from_millis(500);
/// An editor in the terminal goes with that, and one with a window of its own stays for good.
/// Much shorter than what a TUI that is signalled gets to store its sessions.
const EDITOR_LEAVES: Duration = Duration::from_secs(5);
const EDITOR_POLL: Duration = Duration::from_millis(20);
const PROGRAM_STATUS_APP: &str = "maki";
const PROGRAM_STATUS_TITLE_MAX_BYTES: usize = 192;
const PROGRAM_STATUS_MSG_MAX_BYTES: usize = 2048;
const PROGRAM_STATUS_CLEAR: &str = "state=clear";
const PROGRAM_STATUS_ID_MAX_LEN: usize = 32;
const PROGRAM_STATUS_ID_PUNCTUATION: &str = "_.+-";
const TMUX_PANE_VAR: &str = "TMUX_PANE";
const SCREEN_WINDOW_VAR: &str = "WINDOW";
/// A terminal may drop anything longer, and would then bring back whatever was
/// reported before.
const PROGRAM_RESUME_MAX_BYTES: usize = 2048;
const PROGRAM_RESUME_CLEAR: &str = "clear=1";
/// Not the full path, because an update can move the binary.
const RESUME_PROGRAM: &str = "maki";
const RESUME_FLAG: &str = "-r";
const ALLOWED_TOOLS_FLAG: &str = "--allowed-tools";
const DISALLOWED_TOOLS_FLAG: &str = "--disallowed-tools";
const HERDR_TERM_PROGRAM: &str = "herdr";
const REX_TERM_PROGRAM: &str = "rex";
const ITERM2_LC_TERMINAL: &str = "iTerm2";
/// `ratatui-image` gives a Kitty virtual placement no size in cells, and 3.7.10
/// is the first iTerm2 that takes it from the image. Older ones draw nothing.
const ITERM2_KITTY_MIN_VERSION: (u32, u32, u32) = (3, 7, 10);
const MUX_TERM_PREFIXES: [&str; 2] = ["tmux", "screen"];
/// mosh gives its shell no variable with its own name. But mosh-server always
/// sets this one, and ssh does not forward it, so it tells mosh from plain ssh.
const MOSH_CHILD_VAR: &str = "NCURSES_NO_UTF8_ACS";

static CAPS: LazyLock<TerminalCaps> = LazyLock::new(|| {
    TerminalCaps::from_env(|key| env::var_os(key).map(|value| value.to_string_lossy().into()))
});

static PROGRAM_RESUME_TOKEN: OnceLock<String> = OnceLock::new();

pub(crate) struct TerminalGuard;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalMux {
    Zellij,
    Tmux,
    Screen,
    Herdr,
    None,
}

/// Herdr forwards OSC 52 to the client you sit at, even over SSH, and that
/// client skips a write the native clipboard already made. So both go out
/// there: the native write covers a client without wl-copy, xclip or xsel on
/// a terminal that ignores OSC 52.
///
/// Rex does the same for a pane on another host's server, and over SSH the
/// native clipboard is the remote machine's. A macOS host's pasteboard always
/// accepts the write, so stopping there would never reach the user's clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardRoute {
    NativeElseOsc52,
    NativeAndOsc52,
}

/// What the terminal Maki writes to can do, read once from the environment.
/// A multiplexer is that terminal, so its entry wins over the one it runs in.
pub(crate) struct TerminalCaps {
    mux: TerminalMux,
    pub(crate) image_protocol: Option<ProtocolType>,
    pub(crate) clipboard: ClipboardRoute,
}

#[derive(Default)]
struct TerminalEnvironment<'a> {
    term_program: Option<&'a str>,
    wezterm: bool,
    iterm: bool,
    kitty: bool,
    term: Option<&'a str>,
}

struct TmuxClient {
    term_type: String,
    term_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedNotifier {
    Osc9,
    Osc777,
    Bell,
    Notify,
}

pub(crate) struct TerminalNotifier {
    notifier: ResolvedNotifier,
    mux: TerminalMux,
}

impl TerminalNotifier {
    pub(crate) async fn new(configured: NotificationMethod) -> Option<Self> {
        let notifier = resolve_notifier(configured, detect_osc).await?;
        Some(Self {
            notifier,
            mux: caps().mux,
        })
    }

    pub(crate) fn notifier(&self) -> ResolvedNotifier {
        self.notifier
    }

    pub(crate) fn notify(&self, message: &str, reason: &str) -> std::io::Result<()> {
        if matches!(self.notifier, ResolvedNotifier::Notify) {
            desktop_notification(message, reason);
            return Ok(());
        }
        write_sequence(&notification_sequence(
            self.notifier,
            self.mux,
            message,
            reason,
        ))
    }
}

async fn detect_osc() -> Option<ResolvedNotifier> {
    let term_program = env::var("TERM_PROGRAM").ok();
    let term = env::var("TERM").ok();
    let env = TerminalEnvironment {
        term_program: term_program.as_deref(),
        wezterm: env::var_os("WEZTERM_VERSION").is_some(),
        iterm: env::var_os("ITERM_SESSION_ID").is_some()
            || env::var_os("ITERM_PROFILE").is_some()
            || env::var_os("ITERM_PROFILE_NAME").is_some()
            || lc_terminal_is_iterm2(|key| env::var(key).ok()),
        kitty: env::var_os("KITTY_WINDOW_ID").is_some(),
        term: term.as_deref(),
    };
    let tmux = match env.term_program {
        Some(value) if normalize_terminal_id(value) == "tmux" => query_tmux_client().await,
        _ => None,
    };
    auto_osc(&env, tmux.as_ref())
}

fn normalize_terminal_id(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_' | '.'))
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Which OSC a terminal reads, by how it names itself. OSC 777 carries a
/// title and a body, OSC 9 only a body, and iTerm2 is the one that reads
/// just the latter. An unlisted terminal gets nothing here.
fn osc_for(value: &str) -> Option<ResolvedNotifier> {
    match normalize_terminal_id(value).as_str() {
        "ghostty" | "kitty" | "rio" | "warp" | "warpterminal" | "wezterm" | "xtermghostty"
        | "xtermkitty" | "xtermrio" => Some(ResolvedNotifier::Osc777),
        "iterm" | "iterm2" | "itermapp" => Some(ResolvedNotifier::Osc9),
        _ => None,
    }
}

async fn resolve_notifier(
    configured: NotificationMethod,
    detect: impl AsyncFnOnce() -> Option<ResolvedNotifier>,
) -> Option<ResolvedNotifier> {
    match configured {
        NotificationMethod::Off => None,
        NotificationMethod::Osc9 => Some(ResolvedNotifier::Osc9),
        NotificationMethod::Bell => Some(ResolvedNotifier::Bell),
        NotificationMethod::Auto => Some(detect().await.unwrap_or(ResolvedNotifier::Bell)),
        NotificationMethod::Notify => Some(ResolvedNotifier::Notify),
    }
}

fn auto_osc(env: &TerminalEnvironment<'_>, tmux: Option<&TmuxClient>) -> Option<ResolvedNotifier> {
    if let Some(term_program) = env.term_program.filter(|value| !value.trim().is_empty()) {
        if normalize_terminal_id(term_program) == "tmux" {
            return tmux.and_then(|client| {
                client
                    .term_type
                    .split_whitespace()
                    .next()
                    .and_then(osc_for)
                    .or_else(|| osc_for(&client.term_name))
            });
        }
        return osc_for(term_program);
    }
    if env.wezterm || env.kitty {
        Some(ResolvedNotifier::Osc777)
    } else if env.iterm {
        Some(ResolvedNotifier::Osc9)
    } else {
        env.term.and_then(osc_for)
    }
}

async fn query_tmux_client() -> Option<TmuxClient> {
    let child = ProcessCommand::new("tmux")
        .args([
            "display-message",
            "-p",
            "#{client_termtype}\t#{client_termname}",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let output = timeout(TMUX_QUERY_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let output = String::from_utf8(output.stdout).ok()?;
    let (term_type, term_name) = output.trim_end().split_once('\t')?;
    Some(TmuxClient {
        term_type: term_type.into(),
        term_name: term_name.into(),
    })
}

fn sanitize_notification_message(message: &str) -> String {
    let message = sanitized_or_fallback(visible_text(message));
    // OSC 9 reads a leading number as a ConEmu subcommand, so `4;` would
    // turn a progress-looking preview into a progress report.
    if message.starts_with(|c: char| c.is_ascii_digit()) {
        format!(" {message}")
    } else {
        message
    }
}

/// OSC 777 splits title and body on `;`, so a semicolon inside either would
/// shift the fields.
fn sanitize_osc777_field(text: &str) -> String {
    sanitized_or_fallback(visible_text(&text.replace(';', " ")))
}

fn sanitized_or_fallback(text: String) -> String {
    if text.is_empty() {
        FALLBACK_NOTIFICATION_MESSAGE.into()
    } else {
        text
    }
}

/// Control bytes would terminate the OSC payload early or inject new
/// sequences; whitespace runs collapse so spinner frames stay tidy.
fn visible_text(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// OSC 2 sets the window title only; OSC 0 would stomp the icon name too.
fn window_title_sequence(mux: TerminalMux, title: &str) -> String {
    mux.wrap_for_mux(format!("\u{1b}]2;{}\u{7}", visible_text(title)))
}

pub(crate) fn set_window_title(title: &str) -> std::io::Result<()> {
    write_sequence(&window_title_sequence(caps().mux, title))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgramState {
    Idle,
    Working,
    Blocked(BlockedKind),
    Done,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl ProgramState {
    fn fields(self) -> &'static str {
        match self {
            Self::Idle => "state=idle",
            Self::Working => "state=working",
            Self::Blocked(BlockedKind::Permission) => "state=blocked:kind=permission",
            Self::Blocked(BlockedKind::Question) => "state=blocked:kind=question",
            Self::Blocked(BlockedKind::Auth) => "state=blocked:kind=auth",
            Self::Done => "state=done",
            Self::Error => "state=error",
        }
    }
}

struct ProgramStatusReport {
    state: ProgramState,
    title: String,
    msg: Option<String>,
}

pub(crate) struct ProgramStatusReporter {
    mux: TerminalMux,
    id: Option<String>,
    last: Option<ProgramStatusReport>,
}

impl ProgramStatusReporter {
    pub(crate) fn new() -> Self {
        let mux = caps().mux;
        Self {
            mux,
            id: program_status_id(mux, |key| env::var(key).ok()),
            last: None,
        }
    }

    pub(crate) fn report(
        &mut self,
        state: ProgramState,
        title: &str,
        msg: Option<&str>,
    ) -> std::io::Result<()> {
        if self.last.as_ref().is_some_and(|last| {
            last.state == state && last.title == title && last.msg.as_deref() == msg
        }) {
            return Ok(());
        }
        let body = program_status_body(self.id.as_deref(), state, title, msg);
        write_sequence(&self.mux.wrap_for_mux(program_status_osc(&body)))?;
        self.last = Some(ProgramStatusReport {
            state,
            title: title.to_owned(),
            msg: msg.map(str::to_owned),
        });
        Ok(())
    }

    pub(crate) fn clear(&mut self) -> std::io::Result<()> {
        self.last = None;
        let body = program_status_clear_body(self.id.as_deref());
        write_sequence(&self.mux.wrap_for_mux(program_status_osc(&body)))
    }
}

fn program_status_id(mux: TerminalMux, var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let raw = match mux {
        TerminalMux::Tmux => var(TMUX_PANE_VAR)?,
        TerminalMux::Screen => var(SCREEN_WINDOW_VAR)?,
        TerminalMux::Zellij | TerminalMux::Herdr | TerminalMux::None => return None,
    };
    let id = raw.trim_start_matches('%');
    let valid = !id.is_empty()
        && id.len() <= PROGRAM_STATUS_ID_MAX_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || PROGRAM_STATUS_ID_PUNCTUATION.contains(c));
    valid.then(|| id.to_owned())
}

fn program_status_osc(body: &str) -> String {
    format!("\u{1b}]7501;{body}\u{7}")
}

fn program_status_clear_body(id: Option<&str>) -> String {
    let mut body = PROGRAM_STATUS_CLEAR.to_owned();
    push_program_status_id(&mut body, id);
    body
}

fn program_status_body(
    id: Option<&str>,
    state: ProgramState,
    title: &str,
    msg: Option<&str>,
) -> String {
    let mut body = state.fields().to_owned();
    push_program_status_id(&mut body, id);
    body.push_str(":app=");
    body.push_str(PROGRAM_STATUS_APP);
    push_program_status_text(&mut body, "title", title, PROGRAM_STATUS_TITLE_MAX_BYTES);
    if let Some(msg) = msg {
        push_program_status_text(&mut body, "msg", msg, PROGRAM_STATUS_MSG_MAX_BYTES);
    }
    body
}

fn push_program_status_id(body: &mut String, id: Option<&str>) {
    if let Some(id) = id {
        body.push_str(":id=");
        body.push_str(id);
    }
}

fn push_program_status_text(body: &mut String, key: &str, text: &str, max_bytes: usize) {
    let text = visible_text(text);
    let text = &text[..text.floor_char_boundary(max_bytes)];
    if text.is_empty() {
        return;
    }
    body.push(':');
    body.push_str(key);
    body.push('=');
    STANDARD.encode_string(text, body);
}

/// The value of `OSC7577_TOKEN`, which `main` takes out of the environment.
pub fn set_resume_token(token: String) {
    let _ = PROGRAM_RESUME_TOKEN.set(token);
}

/// Never wrapped for tmux (OSC 7577). The secret in a tmux pane belongs to the
/// terminal around it, which would then bring back maki where tmux used to be.
pub(crate) struct ProgramResumeReporter {
    token: &'static str,
    limits: Vec<String>,
    last: Option<(MakiId, String)>,
}

impl ProgramResumeReporter {
    /// GNU screen gets no reports. What does not fit its buffer (256 bytes on
    /// macOS) shows up as garbage on the user's screen.
    pub(crate) fn new(config: &AgentConfig) -> Option<Self> {
        let token = PROGRAM_RESUME_TOKEN.get()?;
        (caps().mux != TerminalMux::Screen).then(|| Self {
            token,
            limits: resume_limits(&config.allowed_tools, &config.disabled_tools),
            last: None,
        })
    }

    /// `None` takes back the last report.
    pub(crate) fn report(&mut self, session: Option<(MakiId, &str)>) {
        if let Some(sequence) = self.update(session)
            && let Err(error) = write_sequence(&sequence)
        {
            tracing::warn!(%error, "failed to report the resume command");
        }
    }

    /// Another program may have taken our place while maki was suspended.
    pub(crate) fn repeat(&mut self) {
        let last = self.last.take();
        self.report(last.as_ref().map(|(id, cwd)| (*id, cwd.as_str())));
    }

    fn update(&mut self, session: Option<(MakiId, &str)>) -> Option<String> {
        if session == self.last.as_ref().map(|(id, cwd)| (*id, cwd.as_str())) {
            return None;
        }
        self.last = session.map(|(id, cwd)| (id, cwd.to_owned()));
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let osc = |fields: &str| program_resume_osc(self.token, process::id(), time, fields);
        session
            .map(|(id, cwd)| osc(&program_resume_fields(id, &self.limits, cwd)))
            .filter(|sequence| sequence.len() <= PROGRAM_RESUME_MAX_BYTES)
            .or_else(|| Some(osc(PROGRAM_RESUME_CLEAR)))
    }
}

/// Nobody types the command of a restart, so a limit missing from it would go
/// unnoticed. `--yolo` must never be added. `--max-turns` and
/// `--max-budget-usd` are not here because the TUI refuses them.
fn resume_limits(allowed_tools: &[String], disallowed_tools: &[String]) -> Vec<String> {
    [
        (ALLOWED_TOOLS_FLAG, allowed_tools),
        (DISALLOWED_TOOLS_FLAG, disallowed_tools),
    ]
    .into_iter()
    .filter(|(_, tools)| !tools.is_empty())
    .flat_map(|(flag, tools)| [flag.to_owned(), tools.join(",")])
    .collect()
}

/// `maki -r` moves a session to the folder it runs in, so without `cwd` a
/// restart could quietly move it. Trust rules in the terminal match on
/// `maki -r <id>`, so anything else goes after the id.
fn program_resume_fields(id: MakiId, limits: &[String], cwd: &str) -> String {
    let id = id.to_string();
    let argv: Vec<String> = [RESUME_PROGRAM, RESUME_FLAG, &id]
        .into_iter()
        .chain(limits.iter().map(String::as_str))
        .map(|arg| STANDARD.encode(arg))
        .collect();
    format!("argv={}:cwd={}", argv.join(","), STANDARD.encode(cwd))
}

fn program_resume_osc(token: &str, pid: u32, time: u64, fields: &str) -> String {
    let body = format!("pid={pid}:time={time}:{fields}");
    let mac: String = Sha256::digest(format!("{body}:{token}"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("\u{1b}]7577;{body}:mac={mac}\u{7}")
}

fn write_mux_sequence(sequence: &str) {
    let _ = write_sequence(&caps().mux.wrap_for_mux(sequence.into()));
}

fn write_sequence(sequence: &str) -> std::io::Result<()> {
    let mut stdout = stdout().lock();
    stdout
        .write_all(sequence.as_bytes())
        .and_then(|()| stdout.flush())
}

fn notification_sequence(
    notifier: ResolvedNotifier,
    mux: TerminalMux,
    message: &str,
    reason: &str,
) -> String {
    match notifier {
        ResolvedNotifier::Osc9 => {
            let message = sanitize_notification_message(message);
            mux.wrap_for_mux(format!("\u{1b}]9;{message}\u{7}"))
        }
        ResolvedNotifier::Osc777 => {
            let reason = sanitize_osc777_field(reason);
            let message = sanitize_osc777_field(message);
            mux.wrap_for_mux(format!("\u{1b}]777;notify;{reason};{message}\u{7}"))
        }
        ResolvedNotifier::Bell => BELL_SEQUENCE.to_string(),
        ResolvedNotifier::Notify => {
            unreachable!("desktop notifications are sent in TerminalNotifier::notify")
        }
    }
}

fn desktop_notification(message: &str, reason: &str) {
    let message = sanitize_notification_message(message);
    let reason = reason.to_string();

    std::thread::spawn(move || {
        if let Err(error) = notify_rust::Notification::new()
            .appname(NOTIFICATION_TITLE)
            .summary(&reason)
            .body(&message)
            .show()
        {
            tracing::warn!(%error, "desktop notification failed");
        }
    });
}

pub(crate) fn caps() -> &'static TerminalCaps {
    &CAPS
}

impl TerminalCaps {
    /// tmux, GNU screen and Zellij pass no graphics through, so images there
    /// would paint escape bytes. Herdr draws kitty images placed with unicode
    /// placeholders, which is what ratatui-image sends, and leaves the cells
    /// blank on an outer terminal without graphics.
    fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let mux = TerminalMux::from_env(&get);
        let image_protocol = match mux {
            TerminalMux::Zellij | TerminalMux::Tmux | TerminalMux::Screen => None,
            TerminalMux::Herdr => Some(ProtocolType::Kitty),
            TerminalMux::None => outer_image_protocol(&get),
        };
        let clipboard = if mux == TerminalMux::Herdr || clipboard_may_be_remote(&get) {
            ClipboardRoute::NativeAndOsc52
        } else {
            ClipboardRoute::NativeElseOsc52
        };
        Self {
            mux,
            image_protocol,
            clipboard,
        }
    }
}

/// Rex sets no SSH variables, and its panes look the same whether the server
/// runs here or on another host, so every Rex pane counts.
fn clipboard_may_be_remote(get: impl Fn(&str) -> Option<String>) -> bool {
    get("TERM_PROGRAM").as_deref() == Some(REX_TERM_PROGRAM)
        || get("SSH_CONNECTION").is_some()
        || get("SSH_TTY").is_some()
}

/// ssh forwards `LC_TERMINAL` and `TERM` but not `TMUX` or `STY`, so for an ssh
/// started inside tmux or screen only `TERM` tells that iTerm2 is not the
/// terminal Maki writes to. mosh logs in over ssh, so it gets `LC_TERMINAL` too,
/// but then it draws the screen itself and drops OSC 9 and images. Zellij before
/// 0.45 drops OSC 9 too and keeps `TERM` as it was, but it does pass the bell on.
fn lc_terminal_is_iterm2(get: impl Fn(&str) -> Option<String>) -> bool {
    get("LC_TERMINAL").as_deref() == Some(ITERM2_LC_TERMINAL)
        && get(MOSH_CHILD_VAR).is_none()
        && TerminalMux::from_env(&get) != TerminalMux::Zellij
        && get("TERM").is_none_or(|term| {
            !MUX_TERM_PREFIXES
                .iter()
                .any(|prefix| term.starts_with(*prefix))
        })
}

/// An allowlist rather than trusting what the terminal advertises: one that
/// claims graphics it does not have paints escape bytes all over the UI. When
/// the guess is wrong anyway, `ui.inline_images = false` is the way out. An
/// unrecognized `TERM_PROGRAM` (some shell configs set it) falls through to
/// `TERM` (forwarded over ssh by kitty/ghostty), and an unset `TERM_PROGRAM`
/// falls through to `LC_TERMINAL=iTerm2` (forwarded over ssh by iTerm2).
fn outer_image_protocol(get: impl Fn(&str) -> Option<String>) -> Option<ProtocolType> {
    let term_program = get("TERM_PROGRAM");
    match term_program.as_deref() {
        Some("ghostty" | "kitty") => return Some(ProtocolType::Kitty),
        Some("WezTerm") => return Some(ProtocolType::Iterm2),
        Some("iTerm.app") => {
            let version = iterm2_version_from_env(&get);
            return Some(iterm2_protocol_for_version(version.as_deref()));
        }
        _ => {}
    }
    if let Some("xterm-kitty" | "xterm-ghostty") = get("TERM").as_deref() {
        return Some(ProtocolType::Kitty);
    }
    if term_program.is_none_or(|value| value.trim().is_empty()) && lc_terminal_is_iterm2(&get) {
        let version = iterm2_version_from_env(&get);
        return Some(iterm2_protocol_for_version(version.as_deref()));
    }
    None
}

fn parse_version_part(part: &str) -> Option<u32> {
    let end = part
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(part.len());
    part.get(..end)?.parse().ok()
}

fn parse_version_triple(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.trim().split('.');
    let major = parse_version_part(parts.next()?)?;
    let minor = parse_version_part(parts.next()?)?;
    let patch = match parts.next() {
        Some(raw) => parse_version_part(raw)?,
        None => 0,
    };
    Some((major, minor, patch))
}

fn iterm2_version_from_env(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    if lc_terminal_is_iterm2(&get)
        && let Some(version) = get("LC_TERMINAL_VERSION").filter(|v| !v.trim().is_empty())
    {
        return Some(version);
    }
    if get("TERM_PROGRAM").as_deref() == Some("iTerm.app") {
        return get("TERM_PROGRAM_VERSION").filter(|v| !v.trim().is_empty());
    }
    None
}

fn iterm2_protocol_for_version(version: Option<&str>) -> ProtocolType {
    if version
        .and_then(parse_version_triple)
        .is_some_and(|v| v >= ITERM2_KITTY_MIN_VERSION)
    {
        ProtocolType::Kitty
    } else {
        ProtocolType::Iterm2
    }
}

impl TerminalMux {
    /// Herdr scrubs ZELLIJ, TMUX and STY from its panes, so any of them seen
    /// here belongs to a multiplexer started inside herdr, the one we talk to.
    fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        if get("ZELLIJ").is_some() {
            Self::Zellij
        } else if get("TMUX").is_some() {
            Self::Tmux
        } else if get("STY").is_some() {
            Self::Screen
        } else if get("TERM_PROGRAM").as_deref() == Some(HERDR_TERM_PROGRAM) {
            Self::Herdr
        } else {
            Self::None
        }
    }

    // tmux and screen need DCS-passthrough with every internal ESC doubled.
    // Without doubling, the `ESC \` in an OSC52 ST terminator would close
    // the DCS wrapper early and truncate the payload.
    // Zellij intercepts OSC52 natively, so we just emit the raw sequence.
    fn wrap_for_mux(&self, sequence: String) -> String {
        match self {
            Self::Zellij | Self::Herdr | Self::None => sequence,
            Self::Tmux => {
                let escaped = sequence.replace('\u{1b}', "\u{1b}\u{1b}");
                format!("\u{1b}Ptmux;{escaped}\u{1b}\\")
            }
            Self::Screen => {
                let escaped = sequence.replace('\u{1b}', "\u{1b}\u{1b}");
                format!("\u{1b}P{escaped}\u{1b}\\")
            }
        }
    }
}

impl TerminalGuard {
    pub(crate) fn init(max_log_bytes: u64) -> Result<(Self, Tui)> {
        let terminal = enter_tui().inspect_err(|_| restore())?;
        // A grammar thread catches its own panics and reports them as errors,
        // so tearing down the screen for one would leave maki running without
        // a UI. Any other panic gets the screen back first, so its message
        // is readable.
        let restore_hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if thread::current().name() == Some(GRAMMAR_THREAD_NAME) {
                tracing::warn!(panic = %info, "grammar thread panicked");
                return;
            }
            stderr::unmute();
            restore();
            restore_hook(info);
        }));
        write_mux_sequence(PUSH_WINDOW_TITLE_SEQUENCE);
        stdout().execute(EnableBracketedPaste)?;
        stdout().execute(EnableMouseCapture)?;
        enable_focus_change();
        push_keyboard_enhancement();
        stderr::mute(max_log_bytes);
        Ok((Self, terminal))
    }
}

/// `ratatui::init` without its panic hook, on the backend that keeps VS16
/// emoji in place.
fn enter_tui() -> io::Result<Tui> {
    terminal::enable_raw_mode()?;
    stdout().execute(EnterAlternateScreen)?;
    Terminal::new(Vs16SafeBackend(CrosstermBackend::new(stdout())))
}

/// `ratatui::restore` panics where it cannot say on stderr that it failed, as on a terminal
/// that was closed, and nothing would be saved then.
fn restore() {
    let _ = ratatui::try_restore();
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let started = Instant::now();
        pop_terminal_modes();
        stderr::unmute();
        restore();
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "terminal restored"
        );
    }
}

/// A job control shell gives each job its own process group. Left in the
/// session leader's group, like when a terminal runs maki as its command,
/// nobody is there to resume us, so the kernel just drops the stop.
#[cfg(unix)]
pub(crate) fn can_suspend() -> bool {
    use rustix::process::{getpgrp, getsid};
    getsid(None).is_ok_and(|session| session != getpgrp())
}

#[cfg(not(unix))]
pub(crate) fn can_suspend() -> bool {
    true
}

pub(crate) fn suspend(terminal: &mut Tui) {
    teardown();
    #[cfg(unix)]
    {
        use rustix::process::{Signal, getpid, kill_process};
        let _ = kill_process(getpid(), Signal::TSTP);
    }
    resume(terminal);
}

pub(crate) fn teardown() {
    pop_terminal_modes();
    terminal::disable_raw_mode().ok();
    stdout().execute(LeaveAlternateScreen).ok();
    stdout().flush().ok();
}

/// [`teardown`] for a terminal of the host, which sets titles of its own. The one from before maki
/// is saved once more until [`take_back`].
#[cfg(unix)]
pub(crate) fn lend() {
    teardown();
    write_mux_sequence(PUSH_WINDOW_TITLE_SEQUENCE);
}

#[cfg(unix)]
pub(crate) fn take_back(terminal: &mut Tui) {
    write_mux_sequence(POP_WINDOW_TITLE_SEQUENCE);
    resume(terminal);
}

/// Set once a shape was sent. xterm takes the reset for a blinking block, so
/// a terminal nobody changed the shape of must not be sent one on exit.
static CURSOR_STYLED: AtomicBool = AtomicBool::new(false);

/// Called where a shape is queued, not where one is picked, since a hidden
/// cursor is sent none.
pub(crate) fn mark_cursor_styled() {
    CURSOR_STYLED.store(true, Ordering::Relaxed);
}

pub(crate) fn cursor_style(style: CursorStyle) -> SetCursorStyle {
    match (style.shape, style.blink) {
        (CursorShape::Default, _) => SetCursorStyle::DefaultUserShape,
        (CursorShape::Block, false) => SetCursorStyle::SteadyBlock,
        (CursorShape::Block, true) => SetCursorStyle::BlinkingBlock,
        (CursorShape::Bar, false) => SetCursorStyle::SteadyBar,
        (CursorShape::Bar, true) => SetCursorStyle::BlinkingBar,
        (CursorShape::Underline, false) => SetCursorStyle::SteadyUnderScore,
        (CursorShape::Underline, true) => SetCursorStyle::BlinkingUnderScore,
    }
}

fn pop_terminal_modes() {
    write_mux_sequence(POP_WINDOW_TITLE_SEQUENCE);
    // An error or panic mid-frame leaves the synchronized update open, and the
    // terminal would hold its output until its own timeout.
    stdout().execute(EndSynchronizedUpdate).ok();
    if CURSOR_STYLED.load(Ordering::Relaxed) {
        stdout().execute(SetCursorStyle::DefaultUserShape).ok();
    }
    stdout().execute(Show).ok();
    stdout().execute(PopKeyboardEnhancementFlags).ok();
    disable_focus_change();
    stdout().execute(DisableMouseCapture).ok();
    stdout().execute(DisableBracketedPaste).ok();
}

pub(crate) fn resume(terminal: &mut Tui) {
    crate::terminal_image::invalidate();
    write_mux_sequence(PUSH_WINDOW_TITLE_SEQUENCE);
    stdout().execute(EnterAlternateScreen).ok();
    stdout().execute(EnableBracketedPaste).ok();
    stdout().execute(EnableMouseCapture).ok();
    enable_focus_change();
    terminal::enable_raw_mode().ok();
    push_keyboard_enhancement();
    let _ = terminal.clear();
}

#[cfg(not(windows))]
fn enable_focus_change() {
    stdout().execute(EnableFocusChange).ok();
}

#[cfg(windows)]
fn enable_focus_change() {}

#[cfg(not(windows))]
fn disable_focus_change() {
    stdout().execute(DisableFocusChange).ok();
}

#[cfg(windows)]
fn disable_focus_change() {}

/// Once a memory pressure event wakes it up, macOS libmalloc prints
/// "MallocStackLogging: can't turn off malloc stack logging" inside every
/// fork(), while the child's fd 2 is still our terminal, so the line lands
/// right on top of the TUI. Our spawns fork because they need setsid, which
/// only the fork path gives on stable Rust. So for the TUI's whole life fd 2
/// writes to a file in the logs dir, where a fatal error still leaves a trace.
/// It gets the terminal back on exit and panic, and the editor is handed
/// the terminal directly, so the agent's forks stay out of it too. A redirected
/// stderr was asked for and is left alone.
///
/// Built on every unix so Linux CI checks it, but muting only on macOS, the
/// one place with noise to hide.
#[cfg(unix)]
mod stderr {
    use std::fs::File;
    use std::io::{IsTerminal, stderr};
    use std::os::fd::{AsFd, OwnedFd};
    use std::process::Stdio;
    use std::sync::OnceLock;

    use maki_storage::log::open_stderr_log;
    use maki_storage::paths::logs_dir;
    use rustix::stdio::dup2_stderr;

    struct Fds {
        terminal: OwnedFd,
        log: File,
    }

    static FDS: OnceLock<Option<Fds>> = OnceLock::new();

    fn open(max_log_bytes: u64) -> Option<Fds> {
        if !cfg!(target_os = "macos") || !stderr().is_terminal() {
            return None;
        }
        let dir = logs_dir().ok()?;
        let log = open_stderr_log(&dir, max_log_bytes)
            .inspect_err(|error| {
                tracing::warn!(
                    dir = %dir.display(),
                    %error,
                    "cannot open stderr.log, fork noise can reach the TUI"
                );
            })
            .ok()?;
        let terminal = stderr().as_fd().try_clone_to_owned().ok()?;
        Some(Fds { terminal, log })
    }

    pub(super) fn mute(max_log_bytes: u64) {
        if let Some(fds) = FDS.get_or_init(|| open(max_log_bytes)) {
            let _ = dup2_stderr(&fds.log);
        }
    }

    pub(super) fn unmute() {
        if let Some(Some(fds)) = FDS.get() {
            let _ = dup2_stderr(&fds.terminal);
        }
    }

    pub(super) fn terminal() -> Stdio {
        match FDS.get() {
            Some(Some(fds)) => fds
                .terminal
                .try_clone()
                .map_or_else(|_| Stdio::inherit(), Stdio::from),
            _ => Stdio::inherit(),
        }
    }
}

#[cfg(not(unix))]
mod stderr {
    use std::process::Stdio;

    pub(super) fn mute(_max_log_bytes: u64) {}
    pub(super) fn unmute() {}
    pub(super) fn terminal() -> Stdio {
        Stdio::inherit()
    }
}

fn push_keyboard_enhancement() {
    if let Err(e) = stdout().execute(PushKeyboardEnhancementFlags(
        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
    )) {
        tracing::warn!(error = %e, "failed to enable keyboard enhancement (Kitty protocol)");
    }
}

static CTRL_H_IS_BACKSPACE: OnceLock<bool> = OnceLock::new();

/// Some terminals send 0x08 for Backspace, the same byte as Ctrl+H. Only the
/// Kitty protocol tells the two apart, so without it both are Backspace, like
/// in readline, unless a plugin asked for `<C-h>`. Windows reports real keys.
///
/// `tty_probe::query` would throw away what you type while maki starts, so we
/// ask through crossterm, which keeps it for the input reader. The price: a
/// terminal that knows the protocol but keeps it off counts as on. Like
/// `appearance::init`, call this before the input reader starts, and only the
/// first call decides.
pub(crate) fn detect_ctrl_h() {
    CTRL_H_IS_BACKSPACE.get_or_init(|| {
        // Where crossterm cannot watch the terminal, such as a piped stdin on
        // macOS, the query would retry forever. The poll fails there instead.
        let kitty_keys = event::poll(Duration::ZERO)
            .and_then(|_| terminal::supports_keyboard_enhancement())
            .unwrap_or(false);
        tracing::info!(kitty_keys, "terminal keyboard protocol");
        cfg!(unix) && !kitty_keys
    });
}

pub(crate) fn ctrl_h_is_backspace() -> bool {
    CTRL_H_IS_BACKSPACE.get().copied().unwrap_or(false)
}

pub(crate) fn edit_temp_content(
    content: &str,
    terminal: &mut Tui,
    stop: &CancelToken,
) -> Result<String, String> {
    let tmp = tempfile::Builder::new()
        .prefix("maki-input-")
        .suffix(".md")
        .tempfile()
        .map_err(|e| format!("Failed to create temp file: {e}"))?;

    std::fs::write(tmp.path(), content).map_err(|e| format!("Failed to write temp file: {e}"))?;

    open_in_editor(tmp.path(), terminal, stop)?;

    std::fs::read_to_string(tmp.path()).map_err(|e| format!("Failed to read edited content: {e}"))
}

/// The exit code of `editor`, or `-1`. Waits for it no longer than `leaves` once maki has to
/// `stop`, and goes on with what it saved by then.
fn wait_for(editor: &mut Child, stop: &CancelToken, leaves: Duration) -> io::Result<i32> {
    let mut stopped_at: Option<Instant> = None;
    loop {
        if let Some(status) = editor.try_wait()? {
            return Ok(status.code().unwrap_or(-1));
        }
        if stop.is_cancelled() && stopped_at.get_or_insert_with(Instant::now).elapsed() >= leaves {
            return Ok(-1);
        }
        thread::sleep(EDITOR_POLL);
    }
}

pub(crate) fn open_in_editor(
    path: &Path,
    terminal: &mut Tui,
    stop: &CancelToken,
) -> Result<i32, String> {
    let editor = env::var("VISUAL")
        .or_else(|_| env::var("EDITOR"))
        .map_err(|_| "Set $VISUAL or $EDITOR to open files".to_string())?;

    let args = split(&editor).map_err(|e| format!("Failed to parse $VISUAL or $EDITOR: {e}"))?;

    if args.is_empty() {
        return Err("Empty $VISUAL or $EDITOR".to_string());
    }

    teardown();

    let result = std::process::Command::new(&args[0])
        .args(&args[1..])
        .arg(path)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(stderr::terminal())
        .spawn()
        .and_then(|mut editor| wait_for(&mut editor, stop, EDITOR_LEAVES));

    resume(terminal);

    result.map_err(|e| format!("Failed to open {editor}: {e} - set $VISUAL or $EDITOR"))
}

pub(crate) fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut sequence = String::new();
    CopyToClipboard::to_clipboard_from(text)
        .write_ansi(&mut sequence)
        .map_err(|e| e.to_string())?;
    let sequence = caps().mux.wrap_for_mux(sequence);
    let mut stdout = stdout().lock();
    stdout
        .write_all(sequence.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    fn env<'a>(term_program: Option<&'a str>) -> TerminalEnvironment<'a> {
        TerminalEnvironment {
            term_program,
            ..TerminalEnvironment::default()
        }
    }

    // Simulates DCS-passthrough parsing: `ESC ESC` becomes one ESC,
    // `ESC \` ends the DCS. Panics on bad input so tests fail loudly.
    fn parse_dcs_passthrough(wrapped: &str, prefix: &str) -> String {
        let body = wrapped
            .strip_prefix(prefix)
            .unwrap_or_else(|| panic!("missing DCS prefix {prefix:?} in {wrapped:?}"));
        let bytes = body.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        loop {
            match bytes.get(i) {
                None => panic!("DCS body missing ST terminator: {body:?}"),
                Some(&0x1B) => match bytes.get(i + 1) {
                    Some(&0x1B) => {
                        out.push(0x1B);
                        i += 2;
                    }
                    Some(&b'\\') => {
                        assert_eq!(
                            i + 2,
                            bytes.len(),
                            "unexpected trailing bytes after DCS ST: {:?}",
                            &bytes[i + 2..]
                        );
                        return String::from_utf8(out).expect("utf-8 body");
                    }
                    Some(b) => panic!("unexpected byte 0x{b:02x} after ESC inside DCS"),
                    None => panic!("lone trailing ESC in DCS body"),
                },
                Some(&b) => {
                    out.push(b);
                    i += 1;
                }
            }
        }
    }

    // Uses the ST terminator that crossterm emits, which puts ESC bytes
    // at the start and in the middle of the payload.
    const OSC52_WITH_ST: &str = "\u{1b}]52;c;SGVsbG8=\u{1b}\\";

    #[tokio::test]
    async fn configured_notification_method_resolves_once() {
        assert_eq!(
            resolve_notifier(NotificationMethod::Osc9, async || panic!(
                "auto detection ran"
            ))
            .await,
            Some(ResolvedNotifier::Osc9)
        );
        assert_eq!(
            resolve_notifier(NotificationMethod::Bell, async || panic!(
                "auto detection ran"
            ))
            .await,
            Some(ResolvedNotifier::Bell)
        );
        assert_eq!(
            resolve_notifier(NotificationMethod::Notify, async || panic!(
                "auto detection ran"
            ))
            .await,
            Some(ResolvedNotifier::Notify),
        );
        assert_eq!(
            resolve_notifier(NotificationMethod::Off, async || panic!(
                "auto detection ran"
            ))
            .await,
            None
        );
        assert_eq!(
            resolve_notifier(NotificationMethod::Auto, async || Some(
                ResolvedNotifier::Osc777
            ))
            .await,
            Some(ResolvedNotifier::Osc777)
        );
        assert_eq!(
            resolve_notifier(NotificationMethod::Auto, async || None).await,
            Some(ResolvedNotifier::Bell)
        );
    }

    fn env_lookup<'a>(env: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key: &str| {
            env.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).into())
        }
    }

    #[test_case(&[("TERM_PROGRAM", HERDR_TERM_PROGRAM)], TerminalMux::Herdr ; "herdr_pane")]
    #[test_case(&[("TERM_PROGRAM", HERDR_TERM_PROGRAM), ("TMUX", "/tmp/tmux")], TerminalMux::Tmux ; "tmux_inside_herdr")]
    #[test_case(&[("TERM_PROGRAM", HERDR_TERM_PROGRAM), ("STY", "1.pts")], TerminalMux::Screen ; "screen_inside_herdr")]
    #[test_case(&[("HERDR_ENV", "1")], TerminalMux::None ; "herdr_env_alone_is_not_a_pane")]
    #[test_case(&[], TerminalMux::None ; "plain_terminal")]
    fn mux_from_env(env: &[(&str, &str)], expected: TerminalMux) {
        assert_eq!(TerminalMux::from_env(env_lookup(env)), expected);
    }

    #[test_case(&[("TERM_PROGRAM", HERDR_TERM_PROGRAM), ("TERM", "xterm-256color")], Some(ProtocolType::Kitty), ClipboardRoute::NativeAndOsc52 ; "herdr_draws_kitty_and_forwards_osc52")]
    #[test_case(&[("TERM_PROGRAM", HERDR_TERM_PROGRAM), ("TMUX", "/tmp/tmux")], None, ClipboardRoute::NativeElseOsc52 ; "tmux_inside_herdr_passes_no_graphics")]
    #[test_case(&[("TERM_PROGRAM", "kitty"), ("TMUX", "/tmp/tmux")], None, ClipboardRoute::NativeElseOsc52 ; "multiplexer_hides_outer_graphics")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TMUX", "/tmp/tmux")], None, ClipboardRoute::NativeElseOsc52 ; "tmux_ignores_stale_lc_terminal")]
    #[test_case(&[("TERM_PROGRAM", "kitty"), ("ZELLIJ", "0")], None, ClipboardRoute::NativeElseOsc52 ; "zellij_passes_no_graphics")]
    #[test_case(&[("TERM_PROGRAM", "WezTerm")], Some(ProtocolType::Iterm2), ClipboardRoute::NativeElseOsc52 ; "wezterm_uses_iterm2")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app")], Some(ProtocolType::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_without_version_uses_osc1337")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("LC_TERMINAL", "OtherTerm"), ("LC_TERMINAL_VERSION", "9.0.0")], Some(ProtocolType::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_ignores_foreign_lc_terminal_version")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("TERM_PROGRAM_VERSION", "3.7")], Some(ProtocolType::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_3_7_without_patch_keeps_osc1337")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("TERM_PROGRAM_VERSION", "3.7.9")], Some(ProtocolType::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_3_7_9_keeps_osc1337")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("TERM_PROGRAM_VERSION", "3.7.10beta3")], Some(ProtocolType::Kitty), ClipboardRoute::NativeElseOsc52 ; "iterm2_3_7_10_uses_kitty")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("TERM_PROGRAM_VERSION", "3.8")], Some(ProtocolType::Kitty), ClipboardRoute::NativeElseOsc52 ; "iterm2_3_8_without_patch_uses_kitty")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TERM", "xterm-256color")], Some(ProtocolType::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_over_ssh_via_lc_terminal")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("LC_TERMINAL_VERSION", "3.7.9"), ("TERM", "xterm-256color")], Some(ProtocolType::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_3_7_9_over_ssh_keeps_osc1337")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("LC_TERMINAL_VERSION", "3.7.10"), ("TERM", "xterm-256color")], Some(ProtocolType::Kitty), ClipboardRoute::NativeElseOsc52 ; "iterm2_3_7_10_over_ssh_uses_kitty")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("LC_TERMINAL_VERSION", "3.7.10"), ("TERM", "tmux-256color")], None, ClipboardRoute::NativeElseOsc52 ; "ssh_from_local_tmux_ignores_lc_terminal")]
    #[test_case(&[("TERM_PROGRAM", "Alacritty"), ("LC_TERMINAL", "iTerm2")], None, ClipboardRoute::NativeElseOsc52 ; "term_program_overrides_leaked_lc_terminal")]
    #[test_case(&[("TERM", "xterm-kitty")], Some(ProtocolType::Kitty), ClipboardRoute::NativeElseOsc52 ; "known_term")]
    #[test_case(&[("TERM_PROGRAM", "unknown"), ("TERM", "xterm-kitty")], Some(ProtocolType::Kitty), ClipboardRoute::NativeElseOsc52 ; "unsupported_program_falls_back_to_term")]
    #[test_case(&[("TERM_PROGRAM", "unknown"), ("TERM", "xterm-256color")], None, ClipboardRoute::NativeElseOsc52 ; "unsupported_program_and_term")]
    #[test_case(&[], None, ClipboardRoute::NativeElseOsc52 ; "missing_env")]
    #[test_case(&[("TERM_PROGRAM", REX_TERM_PROGRAM), ("TERM", "xterm-rex")], None, ClipboardRoute::NativeAndOsc52 ; "rex_pane_may_belong_to_a_remote_server")]
    #[test_case(&[("SSH_CONNECTION", "100.64.0.1 50000 100.64.0.2 22")], None, ClipboardRoute::NativeAndOsc52 ; "ssh_session")]
    #[test_case(&[("SSH_TTY", "/dev/pts/0"), ("TMUX", "/tmp/tmux")], None, ClipboardRoute::NativeAndOsc52 ; "tmux_over_ssh")]
    fn caps_from_env(
        env: &[(&str, &str)],
        image_protocol: Option<ProtocolType>,
        clipboard: ClipboardRoute,
    ) {
        let caps = TerminalCaps::from_env(env_lookup(env));
        assert_eq!(caps.image_protocol, image_protocol);
        assert_eq!(caps.clipboard, clipboard);
    }

    #[test_case(&[("LC_TERMINAL", "iTerm2")], true ; "without_term")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TERM", "xterm-256color")], true ; "direct_ssh")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TERM", "tmux-256color")], false ; "ssh_from_tmux")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TERM", "screen.xterm-256color")], false ; "ssh_from_screen")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TERM", "xterm-256color"), (MOSH_CHILD_VAR, "1")], false ; "mosh")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TERM", "xterm-256color"), ("ZELLIJ", "0")], false ; "zellij_over_ssh")]
    #[test_case(&[("LC_TERMINAL", "OtherTerm"), ("TERM", "xterm-256color")], false ; "other_terminal")]
    fn lc_terminal_names_iterm2_only_outside_a_mux(env: &[(&str, &str)], expected: bool) {
        assert_eq!(lc_terminal_is_iterm2(env_lookup(env)), expected);
    }

    #[test]
    fn auto_rings_inside_herdr_since_it_drops_osc() {
        let herdr = TerminalEnvironment {
            term_program: Some(HERDR_TERM_PROGRAM),
            wezterm: true,
            ..TerminalEnvironment::default()
        };
        assert_eq!(auto_osc(&herdr, None), None);
    }

    #[test_case("Ghostty", Some(ResolvedNotifier::Osc777) ; "ghostty_reads_osc777")]
    #[test_case("WezTerm", Some(ResolvedNotifier::Osc777) ; "wezterm_reads_osc777")]
    #[test_case("kitty", Some(ResolvedNotifier::Osc777) ; "kitty_reads_osc777")]
    #[test_case("WarpTerminal", Some(ResolvedNotifier::Osc777) ; "warp_reads_osc777")]
    #[test_case("rio", Some(ResolvedNotifier::Osc777) ; "rio_reads_osc777")]
    #[test_case("iTerm.app", Some(ResolvedNotifier::Osc9) ; "iterm_reads_only_osc9")]
    #[test_case("Alacritty", None ; "unknown_terminal")]
    fn auto_picks_osc_by_terminal(value: &str, expected: Option<ResolvedNotifier>) {
        assert_eq!(auto_osc(&env(Some(value)), None), expected);
    }

    #[test]
    fn term_program_precedes_terminal_specific_variables() {
        let terminal = TerminalEnvironment {
            term_program: Some("Alacritty"),
            wezterm: true,
            ..TerminalEnvironment::default()
        };
        assert_eq!(auto_osc(&terminal, None), None);
    }

    #[test_case(TerminalEnvironment { wezterm: true, ..TerminalEnvironment::default() }, Some(ResolvedNotifier::Osc777) ; "wezterm_variable")]
    #[test_case(TerminalEnvironment { kitty: true, ..TerminalEnvironment::default() }, Some(ResolvedNotifier::Osc777) ; "kitty_variable")]
    #[test_case(TerminalEnvironment { iterm: true, ..TerminalEnvironment::default() }, Some(ResolvedNotifier::Osc9) ; "iterm_variable")]
    #[test_case(TerminalEnvironment { term: Some("xterm-kitty"), ..TerminalEnvironment::default() }, Some(ResolvedNotifier::Osc777) ; "kitty_term")]
    #[test_case(TerminalEnvironment { term: Some("xterm-ghostty"), ..TerminalEnvironment::default() }, Some(ResolvedNotifier::Osc777) ; "ghostty_term")]
    #[test_case(TerminalEnvironment { term: Some("xterm-256color"), ..TerminalEnvironment::default() }, None ; "unknown_term")]
    fn auto_uses_specific_variables_and_term_fallbacks(
        terminal: TerminalEnvironment<'_>,
        expected: Option<ResolvedNotifier>,
    ) {
        assert_eq!(auto_osc(&terminal, None), expected);
    }

    #[test]
    fn auto_inside_tmux_checks_client_terminal() {
        let terminal = env(Some("tmux"));
        let ghostty = TmuxClient {
            term_type: "ghostty 1.2.3".into(),
            term_name: "xterm-256color".into(),
        };
        assert_eq!(
            auto_osc(&terminal, Some(&ghostty)),
            Some(ResolvedNotifier::Osc777)
        );
        let iterm = TmuxClient {
            term_type: "iterm2 3.5".into(),
            term_name: "xterm-256color".into(),
        };
        assert_eq!(
            auto_osc(&terminal, Some(&iterm)),
            Some(ResolvedNotifier::Osc9)
        );
        // The client termtype is what usually names the terminal, but tmux
        // only fills it for terminals it recognizes, so TERM can carry the answer.
        let ghostty_name = TmuxClient {
            term_type: "xterm-256color".into(),
            term_name: "xterm-ghostty".into(),
        };
        assert_eq!(
            auto_osc(&terminal, Some(&ghostty_name)),
            Some(ResolvedNotifier::Osc777)
        );
        assert_eq!(auto_osc(&terminal, None), None);
    }

    #[test_case(None, ProgramState::Working, "", None, "state=working:app=maki" ; "empty_title_omitted")]
    #[test_case(None, ProgramState::Blocked(BlockedKind::Question), "fix\nbug", Some("Ask"), "state=blocked:kind=question:app=maki:title=Zml4IGJ1Zw==:msg=QXNr" ; "blocked_kind_title_and_msg")]
    #[test_case(Some("3"), ProgramState::Done, "\u{7}\t", None, "state=done:id=3:app=maki" ; "id_and_control_only_title")]
    fn program_status_body_cases(
        id: Option<&str>,
        state: ProgramState,
        title: &str,
        msg: Option<&str>,
        expected: &str,
    ) {
        assert_eq!(program_status_body(id, state, title, msg), expected);
    }

    #[test_case(None, "state=clear" ; "root_clears_everything")]
    #[test_case(Some("3"), "state=clear:id=3" ; "pane_clears_only_its_record")]
    fn program_status_clear_body_cases(id: Option<&str>, expected: &str) {
        assert_eq!(program_status_clear_body(id), expected);
    }

    #[test_case(TerminalMux::Tmux, Some("%3"), Some("3") ; "tmux_pane_without_percent")]
    #[test_case(TerminalMux::Screen, Some("2"), Some("2") ; "screen_window")]
    #[test_case(TerminalMux::None, Some("%3"), None ; "no_mux_uses_root")]
    #[test_case(TerminalMux::Zellij, Some("%3"), None ; "zellij_uses_root")]
    #[test_case(TerminalMux::Tmux, Some("%a b"), None ; "invalid_id_uses_root")]
    #[test_case(TerminalMux::Tmux, None, None ; "missing_var_uses_root")]
    fn program_status_id_cases(mux: TerminalMux, value: Option<&str>, expected: Option<&str>) {
        let id = program_status_id(mux, |_| value.map(str::to_owned));
        assert_eq!(id.as_deref(), expected);
    }

    #[test]
    fn program_status_title_caps_decoded_bytes_on_char_boundary() {
        let long = format!("a{}", "あ".repeat(PROGRAM_STATUS_TITLE_MAX_BYTES));
        let kept = format!("a{}", "あ".repeat((PROGRAM_STATUS_TITLE_MAX_BYTES - 1) / 3));
        let body = program_status_body(None, ProgramState::Idle, &long, None);
        assert!(body.ends_with(&format!(":title={}", STANDARD.encode(&kept))));
    }

    #[test]
    fn program_status_roundtrips_mux_passthrough() {
        let plain = program_status_osc(&program_status_body(
            Some("3"),
            ProgramState::Error,
            "x",
            None,
        ));
        let tmux = TerminalMux::Tmux.wrap_for_mux(plain.clone());
        assert_eq!(parse_dcs_passthrough(&tmux, "\u{1b}Ptmux;"), plain);
    }

    /// Straight from the examples in the spec, like the hashes below.
    const RESUME_TOKEN: &str = "dummy-token-replace-me";
    const RESUME_PID: u32 = 74877;
    const RESUME_TIME: u64 = 1_795_543_200;
    const RESUME_ID: &str = "CiLaxDP7V4wekq41xKp93";
    const RESUME_CWD: &str = "/home/user/src/project";
    const NO_REPORT: &str = "";
    const RESUME_FIELDS: &str =
        "argv=bWFraQ==,LXI=,Q2lMYXhEUDdWNHdla3E0MXhLcDkz:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==";

    #[test_case("argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt", "9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b" ; "command")]
    #[test_case("argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==", "35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1" ; "command_with_cwd")]
    #[test_case(PROGRAM_RESUME_CLEAR, "c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93" ; "clear")]
    fn program_resume_osc_is_signed_like_the_spec(fields: &str, mac: &str) {
        assert_eq!(
            program_resume_osc(RESUME_TOKEN, RESUME_PID, RESUME_TIME, fields),
            format!("\u{1b}]7577;pid=74877:time=1795543200:{fields}:mac={mac}\u{7}")
        );
    }

    #[test_case(&[], &[], "" ; "nothing_to_keep")]
    #[test_case(&[], &["bash", "write"], ",LS1kaXNhbGxvd2VkLXRvb2xz,YmFzaCx3cml0ZQ==" ; "disallowed_tools")]
    #[test_case(&["read"], &["bash"], ",LS1hbGxvd2VkLXRvb2xz,cmVhZA==,LS1kaXNhbGxvd2VkLXRvb2xz,YmFzaA==" ; "both_lists")]
    fn program_resume_keeps_the_limits(allowed: &[&str], disallowed: &[&str], limits: &str) {
        let owned =
            |tools: &[&str]| -> Vec<String> { tools.iter().map(ToString::to_string).collect() };
        let fields = program_resume_fields(
            RESUME_ID.parse().unwrap(),
            &resume_limits(&owned(allowed), &owned(disallowed)),
            RESUME_CWD,
        );
        assert_eq!(
            fields,
            RESUME_FIELDS.replace(":cwd=", &format!("{limits}:cwd="))
        );
    }

    #[test]
    fn program_resume_reports_only_what_changed() {
        let id = RESUME_ID.parse().unwrap();
        let session = Some((id, RESUME_CWD));
        let too_long = "/a".repeat(PROGRAM_RESUME_MAX_BYTES);
        let mut reporter = ProgramResumeReporter {
            token: RESUME_TOKEN,
            limits: Vec::new(),
            last: None,
        };
        for (session, expected) in [
            (None, NO_REPORT),
            (session, RESUME_FIELDS),
            (session, NO_REPORT),
            (None, PROGRAM_RESUME_CLEAR),
            (None, NO_REPORT),
            (session, RESUME_FIELDS),
            (Some((id, &too_long)), PROGRAM_RESUME_CLEAR),
        ] {
            let sequence = reporter.update(session).unwrap_or_default();
            assert_eq!(sequence.is_empty(), expected == NO_REPORT, "{session:?}");
            assert!(sequence.contains(expected), "{session:?}: {sequence:?}");
        }
    }

    #[test]
    fn notification_sequences_encode_message_and_keep_bell_raw() {
        const MESSAGE: &str = "Task complete";
        const REASON: &str = "Turn complete";
        const OSC9_SEQUENCE: &str = "\u{1b}]9;Task complete\u{7}";
        const OSC777_SEQUENCE: &str = "\u{1b}]777;notify;Turn complete;Task complete\u{7}";

        assert_eq!(
            notification_sequence(ResolvedNotifier::Osc9, TerminalMux::None, MESSAGE, REASON),
            OSC9_SEQUENCE
        );
        assert_eq!(
            notification_sequence(ResolvedNotifier::Osc777, TerminalMux::None, MESSAGE, REASON),
            OSC777_SEQUENCE
        );
        assert_eq!(
            notification_sequence(ResolvedNotifier::Bell, TerminalMux::Tmux, MESSAGE, REASON),
            BELL_SEQUENCE
        );
    }

    #[test]
    fn osc777_semicolons_cannot_shift_fields() {
        assert_eq!(
            notification_sequence(ResolvedNotifier::Osc777, TerminalMux::None, "a;b", "c;d",),
            "\u{1b}]777;notify;c d;a b\u{7}"
        );
    }

    #[test_case("\0Task\t\u{7f}complete\u{85}\nnow\u{2003}", "Task complete now" ; "strips_controls_and_collapses_whitespace")]
    #[test_case("\0\t\u{7f}\u{85}\n\u{2003}", FALLBACK_NOTIFICATION_MESSAGE ; "all_control_input_falls_back")]
    #[test_case("4; 50%", " 4; 50%" ; "leading_digit_cannot_read_as_conemu_subcommand")]
    #[test_case("done", "done" ; "text_without_leading_digit_is_untouched")]
    fn sanitize_notification_message_cases(message: &str, expected: &str) {
        assert_eq!(sanitize_notification_message(message), expected);
    }

    #[test_case("\0\t", FALLBACK_NOTIFICATION_MESSAGE ; "empty_field_falls_back")]
    #[test_case("a;b", "a b" ; "semicolon_becomes_space")]
    fn sanitize_osc777_field_cases(field: &str, expected: &str) {
        assert_eq!(sanitize_osc777_field(field), expected);
    }

    #[test]
    fn window_title_sequence_encodes_sanitized_title() {
        const TITLE: &str = "◐ building";
        const OSC2_SEQUENCE: &str = "\u{1b}]2;◐ building\u{7}";

        assert_eq!(
            window_title_sequence(TerminalMux::None, TITLE),
            OSC2_SEQUENCE
        );
        // Control bytes are gone, so what remains cannot terminate the
        // payload or start a new sequence.
        assert_eq!(
            window_title_sequence(TerminalMux::None, "\u{1b}\u{7}pwned\u{85}\ntitle"),
            "\u{1b}]2;pwned title\u{7}"
        );
        assert_eq!(
            window_title_sequence(TerminalMux::None, ""),
            "\u{1b}]2;\u{7}"
        );
    }

    #[test]
    fn window_title_roundtrips_mux_passthrough() {
        const TITLE: &str = "maki";
        const OSC2_SEQUENCE: &str = "\u{1b}]2;maki\u{7}";

        let tmux = window_title_sequence(TerminalMux::Tmux, TITLE);
        let screen = window_title_sequence(TerminalMux::Screen, TITLE);
        assert_eq!(parse_dcs_passthrough(&tmux, "\u{1b}Ptmux;"), OSC2_SEQUENCE);
        assert_eq!(parse_dcs_passthrough(&screen, "\u{1b}P"), OSC2_SEQUENCE);
    }

    #[test]
    fn osc_sequences_roundtrip_mux_passthrough() {
        const MESSAGE: &str = "Task complete";
        const REASON: &str = "Turn complete";
        const OSC9_SEQUENCE: &str = "\u{1b}]9;Task complete\u{7}";
        const OSC777_SEQUENCE: &str = "\u{1b}]777;notify;Turn complete;Task complete\u{7}";

        for (notifier, expected) in [
            (ResolvedNotifier::Osc9, OSC9_SEQUENCE),
            (ResolvedNotifier::Osc777, OSC777_SEQUENCE),
        ] {
            let tmux = notification_sequence(notifier, TerminalMux::Tmux, MESSAGE, REASON);
            let screen = notification_sequence(notifier, TerminalMux::Screen, MESSAGE, REASON);
            assert_eq!(parse_dcs_passthrough(&tmux, "\u{1b}Ptmux;"), expected);
            assert_eq!(parse_dcs_passthrough(&screen, "\u{1b}P"), expected);
        }
    }

    #[test_case(TerminalMux::None ; "none")]
    #[test_case(TerminalMux::Herdr ; "herdr_reads_sequences_raw")]
    fn raw_sequence_is_identity(mux: TerminalMux) {
        assert_eq!(mux.wrap_for_mux(OSC52_WITH_ST.to_string()), OSC52_WITH_ST);
    }

    #[test]
    fn zellij_is_identity_because_it_intercepts_osc52() {
        // Zellij handles OSC52 itself; DCS-wrapping would eat the sequence.
        assert_eq!(
            TerminalMux::Zellij.wrap_for_mux(OSC52_WITH_ST.to_string()),
            OSC52_WITH_ST
        );
    }

    #[test]
    fn tmux_wrap_survives_tmux_passthrough_parser() {
        let wrapped = TerminalMux::Tmux.wrap_for_mux(OSC52_WITH_ST.to_string());
        assert_eq!(
            parse_dcs_passthrough(&wrapped, "\u{1b}Ptmux;"),
            OSC52_WITH_ST
        );
    }

    #[test]
    fn screen_wrap_survives_screen_passthrough_parser() {
        let wrapped = TerminalMux::Screen.wrap_for_mux(OSC52_WITH_ST.to_string());
        assert_eq!(parse_dcs_passthrough(&wrapped, "\u{1b}P"), OSC52_WITH_ST);
    }

    /// One with a window of its own hears nothing of the terminal that went.
    #[cfg(unix)]
    #[test_case("60", true, -1 ; "one_that_stays_holds_up_no_end")]
    #[test_case("0", false, 0 ; "one_that_is_closed_says_how")]
    fn an_editor_is_waited_for(seconds: &str, is_stopped: bool, code: i32) {
        let (trigger, stop) = CancelToken::new();
        if is_stopped {
            trigger.cancel();
        }
        let mut editor = std::process::Command::new("sleep");
        let mut editor = editor.arg(seconds).spawn().unwrap();

        assert_eq!(wait_for(&mut editor, &stop, Duration::ZERO).unwrap(), code);

        let _ = editor.kill();
        let _ = editor.wait();
    }

    // Multiple interior ESC bytes: if any gets left undoubled, the first
    // bare `ESC \` would close the DCS early and truncate everything after.
    #[test]
    fn tmux_preserves_payload_with_multiple_interior_esc_bytes() {
        let payload = "\u{1b}A\u{1b}B\u{1b}C\u{1b}\\";
        let wrapped = TerminalMux::Tmux.wrap_for_mux(payload.to_string());
        assert_eq!(parse_dcs_passthrough(&wrapped, "\u{1b}Ptmux;"), payload);
    }

    #[test]
    fn tmux_wrap_roundtrips_crossterm_osc52_output() {
        let mut sequence = String::new();
        CopyToClipboard::to_clipboard_from("hello, world!")
            .write_ansi(&mut sequence)
            .expect("crossterm write_ansi");
        let wrapped = TerminalMux::Tmux.wrap_for_mux(sequence.clone());
        assert_eq!(parse_dcs_passthrough(&wrapped, "\u{1b}Ptmux;"), sequence);
    }
}

#[cfg(all(test, unix))]
mod pty_tests {
    use std::env;
    use std::io::{Read, stdin};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use maki_providers::test_support::isolated_home;
    use tui_test::logger::Logger;
    use tui_test::terminal::emu::{KeyboardMode, TerminalMode};
    use tui_test::{Backend, Engine, Operation, OperationResult, RunOptions, State};

    use super::TerminalGuard;

    const PANIC_MESSAGE: &str = "panicked with the ui up";
    const TIMEOUT: Duration = Duration::from_secs(30);

    /// The child side of `a_panic_restores_the_terminal`, which runs it in a pty.
    #[test]
    #[ignore = "needs a terminal of its own"]
    fn panics_with_the_ui_up() {
        let (_guard, _terminal) = TerminalGuard::init(0).unwrap();
        stdin().read_exact(&mut [0]).unwrap();
        panic!("{PANIC_MESSAGE}");
    }

    fn state(tui: &Engine) -> Box<State> {
        match tui.execute(Operation::State) {
            Ok(OperationResult::State(state)) => state,
            other => panic!("no terminal state: {other:?}"),
        }
    }

    #[test]
    fn a_panic_restores_the_terminal() {
        let home = isolated_home();
        let tui = Engine::new(
            "panic".into(),
            Arc::new(Logger::disabled()),
            home.path().join("panic.cast"),
        );
        tui.execute(Operation::Run(RunOptions {
            backend: Backend::default(),
            program: env::current_exe().unwrap().to_string_lossy().into_owned(),
            args: [
                "--exact",
                "terminal::pty_tests::panics_with_the_ui_up",
                "--ignored",
                "--nocapture",
            ]
            .map(Into::into)
            .into(),
            profile: Default::default(),
            cols: 100,
            rows: 30,
            cwd: None,
            env: Vec::new(),
            wait_ready: None,
            restart: false,
            timeouts: Default::default(),
            recording: Default::default(),
            style: Default::default(),
        }))
        .unwrap();
        // The keyboard flags go out last, so by then everything else is on.
        let deadline = Instant::now() + TIMEOUT;
        while tui.frame().unwrap().keyboard_mode.is_empty() {
            assert!(Instant::now() < deadline, "{}", state(&tui).text);
            thread::yield_now();
        }

        tui.execute(Operation::Write { data: "x".into() }).unwrap();
        tui.execute(Operation::WaitExit {
            timeout_ms: Some(TIMEOUT.as_millis() as u64),
        })
        .unwrap();

        let state = state(&tui);
        for mode in TerminalMode::ALL {
            assert_eq!(state.modes[mode.name()], mode.default_enabled(), "{mode:?}");
        }
        assert_eq!(state.mouse_mode, "none");
        assert_eq!(tui.frame().unwrap().keyboard_mode, KeyboardMode::empty());
        assert!(state.text.contains(PANIC_MESSAGE), "{}", state.text);
    }
}
