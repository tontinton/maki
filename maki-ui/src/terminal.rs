use shell_words::split;
use std::env;
use std::io::{Write, stdout};
use std::panic;
use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use color_eyre::Result;
use crossterm::Command;
use crossterm::ExecutableCommand;
use crossterm::clipboard::CopyToClipboard;
use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
#[cfg(not(windows))]
use crossterm::event::{DisableFocusChange, EnableFocusChange};
use crossterm::terminal::{
    self, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use maki_agent::UiWaker;
use maki_config::NotificationMethod;
use maki_lua::{CursorShape, CursorStyle};
use tokio::process::Command as ProcessCommand;
use tokio::runtime::Handle;
use tokio::time::timeout;

use crate::terminal_image;

const FALLBACK_NOTIFICATION_MESSAGE: &str = "Maki needs attention";
const NOTIFICATION_TITLE: &str = "Maki";
const BELL_SEQUENCE: &str = "\u{7}";
/// XTPUSHTITLE saves whatever title the shell left on the window, so the
/// matching XTPOPTITLE on exit or suspend hands it back and no plugin
/// title outlives the session. Terminals without a title stack ignore both.
const PUSH_WINDOW_TITLE_SEQUENCE: &str = "\u{1b}[22;2t";
const POP_WINDOW_TITLE_SEQUENCE: &str = "\u{1b}[23;2t";
/// Clears inline graphics before leaving the alternate screen so OSC 1337
/// images do not linger or bleed into scrollback on exit.
const CLEAR_SCREEN_SEQUENCE: &str = "\u{1b}[0m\u{1b}[2J\u{1b}[H";
/// Raw mode is already on when the tmux query runs, so a wedged tmux server
/// must not be able to hang startup with Ctrl-C disabled.
const TMUX_QUERY_TIMEOUT: Duration = Duration::from_millis(500);
const PROGRAM_STATUS_APP: &str = "maki";
const PROGRAM_STATUS_TITLE_MAX_BYTES: usize = 192;
const PROGRAM_STATUS_MSG_MAX_BYTES: usize = 2048;
const PROGRAM_STATUS_CLEAR: &str = "state=clear";
const PROGRAM_STATUS_ID_MAX_LEN: usize = 32;
const PROGRAM_STATUS_ID_PUNCTUATION: &str = "_.+-";
const TMUX_PANE_VAR: &str = "TMUX_PANE";
const SCREEN_WINDOW_VAR: &str = "WINDOW";
const HERDR_TERM_PROGRAM: &str = "herdr";
const ITERM2_LC_TERMINAL: &str = "iTerm2";
/// iTerm2 added Kitty Unicode placeholder virtual placements in 3.7.
const ITERM2_KITTY_MIN_VERSION: (u32, u32) = (3, 7);
const TMUX_CLIENT_FORMAT: &str = "#{client_control_mode}\t#{client_termtype}\t#{client_termname}";
const TMUX_CONTROL_MODE_ON: &str = "1";
const IMAGE_PROTOCOL_UNSET: u8 = u8::MAX;
const IMAGE_PROTOCOL_NONE: u8 = 0;
const IMAGE_PROTOCOL_KITTY: u8 = 1;
const IMAGE_PROTOCOL_ITERM2: u8 = 2;
const IMAGE_PROTOCOL_KITTY_VIRTUAL: u8 = 3;
/// Lock-free coalescing states for `schedule_mux_refresh`: a resize burst while
/// a probe is in flight marks `DIRTY` so the worker runs one follow-up pass.
const MUX_REFRESH_IDLE: u8 = 0;
const MUX_REFRESH_RUNNING: u8 = 1;
const MUX_REFRESH_DIRTY: u8 = 2;

static CAPS: LazyLock<TerminalCaps> = LazyLock::new(|| {
    TerminalCaps::from_env(|key| env::var_os(key).map(|value| value.to_string_lossy().into()))
});
static DYNAMIC_IMAGE_PROTOCOL: DynamicProtocol = DynamicProtocol::new();
static TMUX_CONTROL_MODE: AtomicBool = AtomicBool::new(false);
static MUX_REFRESH_STATE: AtomicU8 = AtomicU8::new(MUX_REFRESH_IDLE);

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardRoute {
    NativeElseOsc52,
    NativeAndOsc52,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageProtocol {
    Kitty,
    /// Kitty virtual placements (`a=T,U=1,f=100,c=cols,r=rows`) for direct
    /// iTerm2 >= 3.7: transmitted once and scrolled via Unicode placeholders
    /// without main-thread download pauses. Not used inside `tmux -CC` because
    /// iTerm2 sets `_tmuxMode` on control-mode panes and swallows APC as a
    /// window title before `KittyImageController` sees it.
    KittyVirtual,
    Iterm2,
}

/// What the terminal Maki writes to can do, read once from the environment.
/// A multiplexer is that terminal, so its entry wins over the one it runs in.
pub(crate) struct TerminalCaps {
    mux: TerminalMux,
    pub(crate) image_protocol: Option<ImageProtocol>,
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

#[derive(Debug, PartialEq, Eq)]
struct TmuxClient {
    control_mode: bool,
    term_type: String,
    term_name: String,
}

/// Starts unset so non-tmux terminals keep their static `TerminalCaps` choice;
/// inside tmux, client probes override this whenever clients attach or detach.
struct DynamicProtocol(AtomicU8);

impl DynamicProtocol {
    const fn new() -> Self {
        Self(AtomicU8::new(IMAGE_PROTOCOL_UNSET))
    }

    fn get(&self, default: Option<ImageProtocol>) -> Option<ImageProtocol> {
        match self.0.load(Ordering::Relaxed) {
            IMAGE_PROTOCOL_NONE => None,
            IMAGE_PROTOCOL_KITTY => Some(ImageProtocol::Kitty),
            IMAGE_PROTOCOL_ITERM2 => Some(ImageProtocol::Iterm2),
            IMAGE_PROTOCOL_KITTY_VIRTUAL => Some(ImageProtocol::KittyVirtual),
            _ => default,
        }
    }

    fn set(&self, default: Option<ImageProtocol>, next: Option<ImageProtocol>) -> bool {
        let previous = self.get(default);
        let encoded = match next {
            None => IMAGE_PROTOCOL_NONE,
            Some(ImageProtocol::Kitty) => IMAGE_PROTOCOL_KITTY,
            Some(ImageProtocol::Iterm2) => IMAGE_PROTOCOL_ITERM2,
            Some(ImageProtocol::KittyVirtual) => IMAGE_PROTOCOL_KITTY_VIRTUAL,
        };
        self.0.store(encoded, Ordering::Relaxed);
        previous != next
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedNotifier {
    Osc9,
    Bell,
    Notify,
}

pub(crate) struct TerminalNotifier {
    notifier: ResolvedNotifier,
    mux: TerminalMux,
}

impl TerminalNotifier {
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
            effective_mux(self.mux),
            message,
        ))
    }
}

pub(crate) async fn probe_mux_and_notifier(
    configured: NotificationMethod,
) -> Option<TerminalNotifier> {
    let tmux_clients = if caps().mux == TerminalMux::Tmux {
        let clients = query_tmux_clients().await;
        if let Some(clients) = clients.as_deref() {
            update_mux_clients(clients);
        }
        clients
    } else {
        None
    };
    let notifier =
        resolve_notifier(configured, || detect_osc9_support(tmux_clients.as_deref())).await?;
    Some(TerminalNotifier {
        notifier,
        mux: caps().mux,
    })
}

pub(crate) fn image_protocol() -> Option<ImageProtocol> {
    DYNAMIC_IMAGE_PROTOCOL.get(caps().image_protocol)
}

fn update_mux_clients(clients: &[TmuxClient]) -> bool {
    let control_mode = tmux_clients_in_control_mode(clients);
    TMUX_CONTROL_MODE.store(control_mode, Ordering::Relaxed);
    let protocol = tmux_image_protocol(clients);
    let changed = DYNAMIC_IMAGE_PROTOCOL.set(caps().image_protocol, protocol);
    if changed {
        terminal_image::invalidate();
    }
    changed
}

/// Re-probes attached tmux clients off the UI thread so switching between
/// `tmux -CC` and a regular tmux attach flips inline images without stalling
/// a resize burst.
pub(crate) fn schedule_mux_refresh(waker: &UiWaker) {
    if caps().mux != TerminalMux::Tmux {
        return;
    }
    let Ok(handle) = Handle::try_current() else {
        return;
    };
    loop {
        match MUX_REFRESH_STATE.load(Ordering::Acquire) {
            MUX_REFRESH_IDLE => {
                if MUX_REFRESH_STATE
                    .compare_exchange(
                        MUX_REFRESH_IDLE,
                        MUX_REFRESH_RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    let waker = waker.clone();
                    handle.spawn(async move {
                        loop {
                            if let Some(clients) = query_tmux_clients().await
                                && update_mux_clients(&clients)
                            {
                                waker.wake();
                            }
                            if MUX_REFRESH_STATE
                                .compare_exchange(
                                    MUX_REFRESH_RUNNING,
                                    MUX_REFRESH_IDLE,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                )
                                .is_ok()
                            {
                                break;
                            }
                            MUX_REFRESH_STATE.store(MUX_REFRESH_RUNNING, Ordering::Release);
                        }
                    });
                    return;
                }
            }
            MUX_REFRESH_RUNNING => {
                if MUX_REFRESH_STATE
                    .compare_exchange(
                        MUX_REFRESH_RUNNING,
                        MUX_REFRESH_DIRTY,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    return;
                }
            }
            _ => return,
        }
    }
}

async fn detect_osc9_support(probed_tmux: Option<&[TmuxClient]>) -> bool {
    let term_program = env::var("TERM_PROGRAM").ok();
    let term = env::var("TERM").ok();
    let env = TerminalEnvironment {
        term_program: term_program.as_deref(),
        wezterm: env::var_os("WEZTERM_VERSION").is_some(),
        iterm: env::var_os("ITERM_SESSION_ID").is_some()
            || env::var_os("ITERM_PROFILE").is_some()
            || env::var_os("ITERM_PROFILE_NAME").is_some()
            || env::var("LC_TERMINAL").ok().as_deref() == Some(ITERM2_LC_TERMINAL),
        kitty: env::var_os("KITTY_WINDOW_ID").is_some(),
        term: term.as_deref(),
    };
    let queried_tmux;
    let tmux = match env.term_program {
        Some(value) if normalize_terminal_id(value) == "tmux" => match probed_tmux {
            Some(clients) => Some(clients),
            None => {
                queried_tmux = query_tmux_clients().await;
                queried_tmux.as_deref()
            }
        },
        _ => None,
    };
    auto_supports_osc9(&env, tmux)
}

fn normalize_terminal_id(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_' | '.'))
        .collect::<String>()
        .to_ascii_lowercase()
}

fn supports_osc9(value: &str) -> bool {
    matches!(
        normalize_terminal_id(value).as_str(),
        "ghostty"
            | "iterm"
            | "iterm2"
            | "itermapp"
            | "kitty"
            | "warp"
            | "warpterminal"
            | "wezterm"
            | "xtermghostty"
            | "xtermkitty"
    )
}

async fn resolve_notifier(
    configured: NotificationMethod,
    auto_supports_osc9: impl AsyncFnOnce() -> bool,
) -> Option<ResolvedNotifier> {
    match configured {
        NotificationMethod::Off => None,
        NotificationMethod::Osc9 => Some(ResolvedNotifier::Osc9),
        NotificationMethod::Bell => Some(ResolvedNotifier::Bell),
        NotificationMethod::Auto => Some(if auto_supports_osc9().await {
            ResolvedNotifier::Osc9
        } else {
            ResolvedNotifier::Bell
        }),
        NotificationMethod::Notify => Some(ResolvedNotifier::Notify),
    }
}

/// `tmux -CC` clients leave `client_termtype` empty because tmux skips outer
/// terminal queries in control mode; iTerm2 is the control-mode host and
/// handles OSC 9 natively.
fn tmux_client_supports_osc9(client: &TmuxClient) -> bool {
    client.control_mode
        || client
            .term_type
            .split_whitespace()
            .next()
            .is_some_and(supports_osc9)
        || supports_osc9(&client.term_name)
}

fn parse_major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.trim().split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor_raw = parts.next()?;
    let minor_digits: String = minor_raw.chars().take_while(char::is_ascii_digit).collect();
    let minor: u32 = minor_digits.parse().ok()?;
    Some((major, minor))
}

fn iterm2_version_from_env(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    if get("LC_TERMINAL").as_deref() == Some(ITERM2_LC_TERMINAL)
        && let Some(version) = get("LC_TERMINAL_VERSION").filter(|v| !v.trim().is_empty())
    {
        return Some(version);
    }
    if get("TERM_PROGRAM").as_deref() == Some("iTerm.app") {
        return get("TERM_PROGRAM_VERSION").filter(|v| !v.trim().is_empty());
    }
    None
}

fn iterm2_protocol_for_version(version: Option<&str>) -> ImageProtocol {
    if version
        .and_then(parse_major_minor)
        .is_some_and(|v| v >= ITERM2_KITTY_MIN_VERSION)
    {
        ImageProtocol::KittyVirtual
    } else {
        ImageProtocol::Iterm2
    }
}

fn tmux_clients_in_control_mode(clients: &[TmuxClient]) -> bool {
    !clients.is_empty() && clients.iter().all(|client| client.control_mode)
}

/// iTerm2 sets `_tmuxMode` on `tmux -CC` panes and intercepts APC (`ESC _ G`)
/// as a legacy window title, so Kitty graphics cannot work inside `tmux -CC`;
/// use OSC 1337 (`Iterm2`) instead.
fn tmux_image_protocol(clients: &[TmuxClient]) -> Option<ImageProtocol> {
    tmux_clients_in_control_mode(clients).then_some(ImageProtocol::Iterm2)
}

/// Under `tmux -CC`, tmux forwards raw OSC and CSI title sequences verbatim in
/// `%output` regardless of `allow-passthrough`, whereas DCS `tmux;` wrappers
/// pass through unstripped and trigger parser corruption in iTerm2 <= 3.7.9
/// when mixed with plain frame output.
fn effective_mux_for(mux: TerminalMux, tmux_control_mode: bool) -> TerminalMux {
    if mux == TerminalMux::Tmux && tmux_control_mode {
        TerminalMux::None
    } else {
        mux
    }
}

fn effective_mux(mux: TerminalMux) -> TerminalMux {
    effective_mux_for(mux, TMUX_CONTROL_MODE.load(Ordering::Relaxed))
}

fn auto_supports_osc9(env: &TerminalEnvironment<'_>, tmux: Option<&[TmuxClient]>) -> bool {
    if let Some(term_program) = env.term_program.filter(|value| !value.trim().is_empty()) {
        if normalize_terminal_id(term_program) == "tmux" {
            return tmux.is_some_and(|clients| {
                !clients.is_empty() && clients.iter().all(tmux_client_supports_osc9)
            });
        }
        return supports_osc9(term_program);
    }
    env.wezterm || env.iterm || env.kitty || env.term.is_some_and(supports_osc9)
}

fn parse_tmux_clients(output: &str) -> Vec<TmuxClient> {
    output
        .lines()
        .filter_map(|line| {
            let (control_mode, rest) = line.split_once('\t')?;
            let (term_type, term_name) = rest.split_once('\t')?;
            Some(TmuxClient {
                control_mode: control_mode == TMUX_CONTROL_MODE_ON,
                term_type: term_type.into(),
                term_name: term_name.into(),
            })
        })
        .collect()
}

async fn query_tmux_clients() -> Option<Vec<TmuxClient>> {
    let mut command = ProcessCommand::new("tmux");
    command.arg("list-clients");
    if let Some(pane) = env::var_os(TMUX_PANE_VAR).filter(|pane| !pane.is_empty()) {
        command.arg("-t").arg(pane);
    }
    let child = command
        .args(["-F", TMUX_CLIENT_FORMAT])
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
    Some(parse_tmux_clients(&output))
}

fn sanitize_notification_message(message: &str) -> String {
    let sanitized = visible_text(message);
    if sanitized.is_empty() {
        FALLBACK_NOTIFICATION_MESSAGE.into()
    } else {
        sanitized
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
    write_sequence(&window_title_sequence(effective_mux(caps().mux), title))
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
        write_sequence(&effective_mux(self.mux).wrap_for_mux(program_status_osc(&body)))?;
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
        write_sequence(&effective_mux(self.mux).wrap_for_mux(program_status_osc(&body)))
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

fn write_mux_sequence(sequence: &str) {
    let _ = write_sequence(&effective_mux(caps().mux).wrap_for_mux(sequence.into()));
}

fn write_sequence(sequence: &str) -> std::io::Result<()> {
    let mut stdout = stdout().lock();
    stdout
        .write_all(sequence.as_bytes())
        .and_then(|()| stdout.flush())
}

fn notification_sequence(notifier: ResolvedNotifier, mux: TerminalMux, message: &str) -> String {
    match notifier {
        ResolvedNotifier::Osc9 => {
            let message = sanitize_notification_message(message);
            mux.wrap_for_mux(format!("\u{1b}]9;{message}\u{7}"))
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
    /// GNU screen, Zellij and regular tmux pass no graphics through, so images
    /// there would paint escape bytes. Tmux starts disabled here and enables
    /// iTerm2 graphics dynamically once `probe_mux_and_notifier` confirms every
    /// attached client is in control mode (`tmux -CC`). Herdr draws kitty
    /// images placed with unicode placeholders, which is what ratatui-image
    /// sends, and leaves the cells blank on an outer terminal without graphics.
    fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let mux = TerminalMux::from_env(&get);
        let (image_protocol, clipboard) = match mux {
            TerminalMux::Zellij | TerminalMux::Tmux | TerminalMux::Screen => {
                (None, ClipboardRoute::NativeElseOsc52)
            }
            TerminalMux::Herdr => (Some(ImageProtocol::Kitty), ClipboardRoute::NativeAndOsc52),
            TerminalMux::None => (outer_image_protocol(&get), ClipboardRoute::NativeElseOsc52),
        };
        Self {
            mux,
            image_protocol,
            clipboard,
        }
    }
}

/// An allowlist rather than trusting what the terminal advertises: one that
/// claims graphics it does not have paints escape bytes all over the UI. When
/// the guess is wrong anyway, `ui.inline_images = false` is the way out. An
/// unrecognized `TERM_PROGRAM` (some shell configs set it) falls through to
/// `TERM` (forwarded over ssh by kitty/ghostty), and an unset `TERM_PROGRAM`
/// falls through to `LC_TERMINAL=iTerm2` (forwarded over ssh by iTerm2).
fn outer_image_protocol(get: impl Fn(&str) -> Option<String>) -> Option<ImageProtocol> {
    let term_program = get("TERM_PROGRAM");
    match term_program.as_deref() {
        Some("ghostty" | "kitty") => return Some(ImageProtocol::Kitty),
        Some("WezTerm") => return Some(ImageProtocol::Iterm2),
        Some("iTerm.app") => {
            let version = iterm2_version_from_env(&get);
            return Some(iterm2_protocol_for_version(version.as_deref()));
        }
        _ => {}
    }
    if let Some("xterm-kitty" | "xterm-ghostty") = get("TERM").as_deref() {
        return Some(ImageProtocol::Kitty);
    }
    if term_program.is_none_or(|value| value.trim().is_empty())
        && get("LC_TERMINAL").as_deref() == Some(ITERM2_LC_TERMINAL)
    {
        let version = iterm2_version_from_env(&get);
        return Some(iterm2_protocol_for_version(version.as_deref()));
    }
    None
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
    pub(crate) fn init(max_log_bytes: u64) -> Result<(Self, ratatui::DefaultTerminal)> {
        let terminal = ratatui::init();
        // Runs before the restore hook ratatui::init just chained, so its
        // errors and the panic message reach the screen.
        let restore_hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            stderr::unmute();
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

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let started = Instant::now();
        let _ = write_sequence(CLEAR_SCREEN_SEQUENCE);
        pop_terminal_modes();
        stderr::unmute();
        ratatui::restore();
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

pub(crate) fn suspend(terminal: &mut ratatui::DefaultTerminal) {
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

pub(crate) fn resume(terminal: &mut ratatui::DefaultTerminal) {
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

pub(crate) fn edit_temp_content(
    content: &str,
    terminal: &mut ratatui::DefaultTerminal,
) -> Result<String, String> {
    let tmp = tempfile::Builder::new()
        .prefix("maki-input-")
        .suffix(".md")
        .tempfile()
        .map_err(|e| format!("Failed to create temp file: {e}"))?;

    std::fs::write(tmp.path(), content).map_err(|e| format!("Failed to write temp file: {e}"))?;

    open_in_editor(tmp.path(), terminal)?;

    std::fs::read_to_string(tmp.path()).map_err(|e| format!("Failed to read edited content: {e}"))
}

pub(crate) fn open_in_editor(
    path: &Path,
    terminal: &mut ratatui::DefaultTerminal,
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
        .status();

    resume(terminal);

    match result {
        Ok(status) => Ok(status.code().unwrap_or(-1)),
        Err(e) => Err(format!(
            "Failed to open {editor}: {e} - set $VISUAL or $EDITOR"
        )),
    }
}

pub(crate) fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut sequence = String::new();
    CopyToClipboard::to_clipboard_from(text)
        .write_ansi(&mut sequence)
        .map_err(|e| e.to_string())?;
    let sequence = effective_mux(caps().mux).wrap_for_mux(sequence);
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
            resolve_notifier(NotificationMethod::Auto, async || true).await,
            Some(ResolvedNotifier::Osc9)
        );
        assert_eq!(
            resolve_notifier(NotificationMethod::Auto, async || false).await,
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

    #[test_case(&[("TERM_PROGRAM", HERDR_TERM_PROGRAM), ("TERM", "xterm-256color")], Some(ImageProtocol::Kitty), ClipboardRoute::NativeAndOsc52 ; "herdr_draws_kitty_and_forwards_osc52")]
    #[test_case(&[("TERM_PROGRAM", HERDR_TERM_PROGRAM), ("TMUX", "/tmp/tmux")], None, ClipboardRoute::NativeElseOsc52 ; "tmux_inside_herdr_passes_no_graphics")]
    #[test_case(&[("TERM_PROGRAM", "kitty"), ("TMUX", "/tmp/tmux")], None, ClipboardRoute::NativeElseOsc52 ; "multiplexer_hides_outer_graphics")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TMUX", "/tmp/tmux")], None, ClipboardRoute::NativeElseOsc52 ; "tmux_ignores_stale_lc_terminal")]
    #[test_case(&[("TERM_PROGRAM", "kitty"), ("ZELLIJ", "0")], None, ClipboardRoute::NativeElseOsc52 ; "zellij_passes_no_graphics")]
    #[test_case(&[("TERM_PROGRAM", "WezTerm")], Some(ImageProtocol::Iterm2), ClipboardRoute::NativeElseOsc52 ; "wezterm_uses_iterm2")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app")], Some(ImageProtocol::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_without_version_uses_osc1337")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("LC_TERMINAL", "OtherTerm"), ("LC_TERMINAL_VERSION", "9.0.0")], Some(ImageProtocol::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_ignores_foreign_lc_terminal_version")]
    #[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("TERM_PROGRAM_VERSION", "3.7.10")], Some(ImageProtocol::KittyVirtual), ClipboardRoute::NativeElseOsc52 ; "iterm2_3_7_uses_kitty_virtual")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("TERM", "xterm-256color")], Some(ImageProtocol::Iterm2), ClipboardRoute::NativeElseOsc52 ; "iterm2_over_ssh_via_lc_terminal")]
    #[test_case(&[("LC_TERMINAL", "iTerm2"), ("LC_TERMINAL_VERSION", "3.7.10"), ("TERM", "xterm-256color")], Some(ImageProtocol::KittyVirtual), ClipboardRoute::NativeElseOsc52 ; "iterm2_3_7_over_ssh_uses_kitty_virtual")]
    #[test_case(&[("TERM_PROGRAM", "Alacritty"), ("LC_TERMINAL", "iTerm2")], None, ClipboardRoute::NativeElseOsc52 ; "term_program_overrides_leaked_lc_terminal")]
    #[test_case(&[("TERM", "xterm-kitty")], Some(ImageProtocol::Kitty), ClipboardRoute::NativeElseOsc52 ; "known_term")]
    #[test_case(&[("TERM_PROGRAM", "unknown"), ("TERM", "xterm-kitty")], Some(ImageProtocol::Kitty), ClipboardRoute::NativeElseOsc52 ; "unsupported_program_falls_back_to_term")]
    #[test_case(&[("TERM_PROGRAM", "unknown"), ("TERM", "xterm-256color")], None, ClipboardRoute::NativeElseOsc52 ; "unsupported_program_and_term")]
    #[test_case(&[], None, ClipboardRoute::NativeElseOsc52 ; "missing_env")]
    fn caps_from_env(
        env: &[(&str, &str)],
        image_protocol: Option<ImageProtocol>,
        clipboard: ClipboardRoute,
    ) {
        let caps = TerminalCaps::from_env(env_lookup(env));
        assert_eq!(caps.image_protocol, image_protocol);
        assert_eq!(caps.clipboard, clipboard);
    }

    #[test]
    fn auto_rings_inside_herdr_since_it_drops_osc9() {
        let herdr = TerminalEnvironment {
            term_program: Some(HERDR_TERM_PROGRAM),
            wezterm: true,
            ..TerminalEnvironment::default()
        };
        assert!(!auto_supports_osc9(&herdr, None));
    }

    #[test]
    fn auto_supports_known_osc9_terminals() {
        for value in ["Ghostty", "iTerm.app", "kitty", "WarpTerminal", "WezTerm"] {
            assert!(
                auto_supports_osc9(&env(Some(value)), None),
                "terminal: {value}"
            );
        }
    }

    #[test]
    fn term_program_precedes_terminal_specific_variables() {
        let terminal = TerminalEnvironment {
            term_program: Some("Alacritty"),
            wezterm: true,
            ..TerminalEnvironment::default()
        };
        assert!(!auto_supports_osc9(&terminal, None));
    }

    #[test]
    fn auto_uses_specific_variables_and_term_fallbacks() {
        for terminal in [
            TerminalEnvironment {
                wezterm: true,
                ..TerminalEnvironment::default()
            },
            TerminalEnvironment {
                iterm: true,
                ..TerminalEnvironment::default()
            },
            TerminalEnvironment {
                kitty: true,
                ..TerminalEnvironment::default()
            },
            TerminalEnvironment {
                term: Some("xterm-kitty"),
                ..TerminalEnvironment::default()
            },
            TerminalEnvironment {
                term: Some("xterm-ghostty"),
                ..TerminalEnvironment::default()
            },
        ] {
            assert!(auto_supports_osc9(&terminal, None));
        }
        let terminal = TerminalEnvironment {
            term: Some("xterm-256color"),
            ..TerminalEnvironment::default()
        };
        assert!(!auto_supports_osc9(&terminal, None));
    }

    #[test]
    fn auto_inside_tmux_checks_client_terminal() {
        let terminal = env(Some("tmux"));
        let ghostty = [TmuxClient {
            control_mode: false,
            term_type: "ghostty 1.2.3".into(),
            term_name: "xterm-256color".into(),
        }];
        assert!(auto_supports_osc9(&terminal, Some(&ghostty)));
        let ghostty_name = [TmuxClient {
            control_mode: false,
            term_type: "xterm-256color".into(),
            term_name: "xterm-ghostty".into(),
        }];
        assert!(auto_supports_osc9(&terminal, Some(&ghostty_name)));
        let control_mode = [TmuxClient {
            control_mode: true,
            term_type: String::new(),
            term_name: "xterm-256color".into(),
        }];
        assert!(auto_supports_osc9(&terminal, Some(&control_mode)));
        let mixed = [
            TmuxClient {
                control_mode: true,
                term_type: String::new(),
                term_name: "xterm-256color".into(),
            },
            TmuxClient {
                control_mode: false,
                term_type: "Alacritty".into(),
                term_name: "xterm-256color".into(),
            },
        ];
        assert!(!auto_supports_osc9(&terminal, Some(&mixed)));
        assert!(!auto_supports_osc9(&terminal, Some(&[])));
        assert!(!auto_supports_osc9(&terminal, None));
    }

    #[test_case("1\t\txterm-256color\n", Some(ImageProtocol::Iterm2) ; "single_control_mode_client")]
    #[test_case("1\t\txterm-256color\n1\t\txterm-256color\n", Some(ImageProtocol::Iterm2) ; "multiple_control_mode_clients")]
    #[test_case("1\t\txterm-256color\n0\tghostty 1.2\txterm-ghostty\n", None ; "mixed_control_and_regular_clients")]
    #[test_case("0\tiTerm2 3.7.9\txterm-256color\n", None ; "regular_tmux_client")]
    #[test_case("", None ; "detached_session")]
    fn tmux_clients_resolve_image_protocol(listing: &str, expected: Option<ImageProtocol>) {
        let clients = parse_tmux_clients(listing);
        assert_eq!(tmux_image_protocol(&clients), expected);
    }

    #[test_case(TerminalMux::Tmux, true, TerminalMux::None ; "tmux_control_mode_emits_raw_sequences")]
    #[test_case(TerminalMux::Tmux, false, TerminalMux::Tmux ; "regular_tmux_keeps_dcs_passthrough")]
    #[test_case(TerminalMux::Screen, true, TerminalMux::Screen ; "other_muxes_unaffected")]
    fn effective_mux_unwraps_only_tmux_control_mode(
        mux: TerminalMux,
        control_mode: bool,
        expected: TerminalMux,
    ) {
        assert_eq!(effective_mux_for(mux, control_mode), expected);
    }

    #[test]
    fn dynamic_protocol_reports_only_real_transitions() {
        let state = DynamicProtocol::new();
        assert_eq!(state.get(None), None);
        assert!(!state.set(None, None));
        assert!(state.set(None, Some(ImageProtocol::Iterm2)));
        assert_eq!(state.get(None), Some(ImageProtocol::Iterm2));
        assert!(!state.set(None, Some(ImageProtocol::Iterm2)));
        assert!(state.set(None, Some(ImageProtocol::KittyVirtual)));
        assert_eq!(state.get(None), Some(ImageProtocol::KittyVirtual));
        assert!(state.set(None, None));
        assert_eq!(state.get(None), None);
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

    #[test]
    fn notification_sequences_encode_message_and_keep_bell_raw() {
        const MESSAGE: &str = "Task complete";
        const OSC9_SEQUENCE: &str = "\u{1b}]9;Task complete\u{7}";

        assert_eq!(
            notification_sequence(ResolvedNotifier::Osc9, TerminalMux::None, MESSAGE),
            OSC9_SEQUENCE
        );
        assert_eq!(
            notification_sequence(ResolvedNotifier::Bell, TerminalMux::Tmux, MESSAGE),
            BELL_SEQUENCE
        );
    }

    #[test_case("\0Task\t\u{7f}complete\u{85}\nnow\u{2003}", "Task complete now" ; "strips_controls_and_collapses_whitespace")]
    #[test_case("\0\t\u{7f}\u{85}\n\u{2003}", FALLBACK_NOTIFICATION_MESSAGE ; "all_control_input_falls_back")]
    fn sanitize_notification_message_cases(message: &str, expected: &str) {
        assert_eq!(sanitize_notification_message(message), expected);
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
    fn osc9_roundtrips_mux_passthrough() {
        const MESSAGE: &str = "Task complete";
        const OSC9_SEQUENCE: &str = "\u{1b}]9;Task complete\u{7}";

        let tmux = notification_sequence(ResolvedNotifier::Osc9, TerminalMux::Tmux, MESSAGE);
        let screen = notification_sequence(ResolvedNotifier::Osc9, TerminalMux::Screen, MESSAGE);
        assert_eq!(parse_dcs_passthrough(&tmux, "\u{1b}Ptmux;"), OSC9_SEQUENCE);
        assert_eq!(parse_dcs_passthrough(&screen, "\u{1b}P"), OSC9_SEQUENCE);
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
