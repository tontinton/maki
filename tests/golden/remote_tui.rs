//! The TUI on a host elsewhere, with the real binary on both ends and a terminal in
//! memory: over the fake ssh of [`crate::remote`], and beside it on this machine.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{BufRead, BufReader, Read, Write};
use std::iter::repeat_n;
use std::mem;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use maki_acp::daemon::Place;
use maki_storage::StateDir;
use rustix::process::{Pid, Signal, kill_process, setsid};
use rustix::termios::{LocalModes, tcgetattr};
use serde_json::{Value, json};
use test_case::test_case;

use crate::harness::{BASH_TOOL, HANG_GUARD, MODEL, Sandbox, assert_append_only};
use crate::remote::{BANNER, HOST, REMOTE_FLAG, Remote, SSH, poll, processes_under};
use crate::scripted_provider::{ScriptedProvider, Turn, gate};

const COLUMNS: usize = 120;
const ROWS: usize = 40;
const ESCAPE: char = '\u{1b}';
const BELL: char = '\u{7}';
const TERM_VAR: &str = "TERM";
const TERM: &str = "xterm-256color";
const ENTER: &str = "\r";
const EXIT_LINE: &str = "/exit\r";

const OTHER_FOLDER: &str = "other";
const PROJECT_DIR: &str = ".maki";
const PROJECT_INIT: &str = "init.lua";
const TRUST_KEYS: &str = "t/y";
const YES: &str = "y";
const NOT_NOW: &str = "n";
const HOW_TO_TRUST: &str = "maki trust add";
const BROKEN_INIT: &str = "error('nobody trusted this file')";
const FIRST: &str = "say something";
const FIRST_ANSWER: &str = "Something it is.";
const SECOND: &str = "run the echo";
const SECOND_ANSWER: &str = "It echoed.";
const THIRD: &str = "take your time";
const THIRD_ANSWER: &str = "That took a while.";
const CUT_ANSWER: &str = "Half of an ans";
/// What the tab says once the next host has its session.
const CUT_OFF: &str = "The host ended, and with it all that ran";
const CALL: &str = "toolu_echo";
const ASKS: &str = "Permission Required";
const RESUMES: &str = "maki --remote box:";
const READY: &str = "[BUILD]";
const PASSWORD: &str = "me@box's password:";
const TYPED_AHEAD: &str = "hunter2";
/// A password that is typed on after the end of what asked for it.
const HALF_TYPED: &str = "hunt";
/// Says what colors there are, so nothing asks the terminal and reads what was typed.
const COLORS: (&str, &str) = ("COLORTERM", "truecolor");
/// The first answer, the call and its answer, and the last one.
const MODEL_REQUESTS: usize = 4;
const LOCAL: &str = "local";
/// The sequence by which a terminal learns how to open the session again, and its secret.
const RESUME_REPORT: &str = "]7577;";
const RESUME_TOKEN: (&str, &str) = ("OSC7577_TOKEN", "secret");
const RESUME_COMMAND: &str = ":argv=";
const LIST_THERE: &str = "local · Sessions";
/// Filters every session out of the list.
const NO_TITLE: &str = "zz";
const NULL: &str = "/dev/null";
/// 128 and the number of the signal, as a shell reports one.
const HUNG_UP: i32 = 129;
const TERMINATED: i32 = 143;
const STATE: &str = ".local/state/maki";
const LOCK_EXTENSION: &str = "lock";
const PRIVATE_DIR_MODE: u32 = 0o700;
const SOCKET_MODE: u32 = 0o600;
const OLDER_VERSION: &str = "0.0.7";
/// Nobody has it, so nothing that stops the hosts hits a process.
const NO_PID: u32 = u32::MAX;
const HOST_STATUS: &str = "maki/host/status";
const RELOAD_LINE: &str = "/reload\r";
const FORCED_RELOAD_LINE: &str = "/reload!\r";
const STOPS_A_HOST: &str = "maki serve stop";
const NOT_RELOADED: &str = "Not reloaded, as the host still works";
const CONNECT_AGAIN: &str = "Enter: connect again";
const TERMINAL_LINE: &str = "/terminal\r";
const LEAVE_SHELL: &str = "exit\r";
const FAIL_SHELL: &str = "exit 3\r";
/// The line goes on, and can be wider than the terminal.
const BACK_BY_ENTER: &str = "Press Enter to go back";
/// When somebody presses a key again that did nothing.
const NEXT_TRY: Duration = Duration::from_millis(200);
/// The shell works it out, so its echo does not have it.
const SUM: &str = "echo $((6 * 7))-there\r";
const SUMMED: &str = "42-there";
/// What a program that died leaves on: another screen, other mouse and cursor keys, no echo.
const BREAKS: &str = r"printf '\033[?1049h\033[?1005h\033[?1h'; stty -echo";
/// Where a terminal may switch to its other screen without the cursor, or with it.
const OTHER_SCREEN: [&str; 2] = ["1047", "1049"];
/// A line goes on in the next row. Every terminal starts with that on.
const WRAPS: &str = "7";
/// Where rows count from. To switch it puts the cursor in the corner, on or off.
const ORIGIN: &str = "6";
const SAVE_CURSOR: &str = "7";
const RESTORE_CURSOR: &str = "8";
/// The cursor and the end of a frame, which maki switches as it draws.
const OF_A_FRAME: [&str; 2] = ["25", "2026"];
const COMES_BACK: &str = "`exit` goes back to the chat";
const KEY_LINE: &str = "export ANTHROPIC_API_KEY=";
const PROFILE: &str = ".profile";
const LOGIN_COMMAND: &str = "/login";
const LOGIN_SHELL: [&str; 2] = ["/bin/sh", "-l"];
const LEFT_ON: &str = "the terminal is not as it was before the shell";
const OVERWRITTEN: &str = "maki wrote over what the shell printed";
const SHELL_STAYED: &str = "the shell outlived its terminal";
const UNSENT: &str = "Not sent, still in the input: ";
const CTRL_C: &str = "\u{3}";
/// 128 and the number of SIGINT.
const INTERRUPTED: i32 = 130;

const NO_TERMINAL: &str = "cannot open a terminal";
const NO_PROJECT: &str = "the test ships a gated file";
const STARTED_UNASKED: &str = "the host started before its folder had an answer";
const NOT_STARTED: &str = "maki does not start";
const NEVER_SHOWN: &str = "the screen never came to show";
const NEVER_ENDED: &str = "maki never exited";
const NOT_SAVED: &str = "what was said never got to the session file";
const IN_THE_INPUT: &str = "a prompt that ran came back in the input";
const RAN_UNASKED: &str = "the next host ran by itself what waited";
const NO_WAY: &str = "the refusal names no command";
const SSH_STAYED: &str = "an ssh outlived the TUI";
const NO_HOST: &str = "cannot stand in for a host";
const LISTEN_ARGS: [&str; 3] = ["serve", "--listen", "127.0.0.1:0"];
const SECRET_ARGS: [&str; 2] = ["serve", "secret"];
const INVITES: &str = "maki --remote ";
const ASKS_FOR_SECRET: &str = "Secret, as";
const NO_INVITATION: &str = "the listener printed no link";
const NO_LAST_TARGET: &str = "no session was opened with --remote yet";
/// The maki of a host, as a person types it for the shell there.
const MAKI_THERE: &str = r#"env PATH="$PATH"":$HOME/.local/bin:$HOME/.cargo/bin" maki"#;
const THERE_PLACEHOLDER: &str = "{maki}";
const ENDED_FOR_ONE: &str = "a reload ended the host of somebody else's run";
const LEAKED: &str = "what was typed for a password got to the chat";
const NOT_ONE_HOST: &str = "the folder does not have exactly one host";

/// What a terminal shows, as far as the text goes.
struct Screen {
    cells: Vec<char>,
    row: usize,
    column: usize,
    /// Where the cursor was as somebody saved that.
    saved: (usize, usize),
    /// The start of a sequence the last read cut.
    cut: String,
    /// The last [`RESUME_REPORT`].
    resume: String,
    /// What is switched on.
    modes: BTreeSet<String>,
    /// Somebody asked where the cursor is, as the trust card does.
    is_asked: bool,
    /// Nobody reads on.
    is_closed: bool,
    ended: bool,
}

impl Screen {
    fn new() -> Self {
        Self {
            cells: vec![' '; COLUMNS * ROWS],
            row: 0,
            column: 0,
            saved: (0, 0),
            cut: String::new(),
            resume: String::new(),
            modes: BTreeSet::from([WRAPS.into()]),
            is_asked: false,
            is_closed: false,
            ended: false,
        }
    }

    fn text(&self) -> String {
        let rows = self.cells.chunks(COLUMNS);
        let rows = rows.map(|row| row.iter().collect::<String>().trim_end().to_owned());
        rows.collect::<Vec<_>>().join("\n")
    }

    fn write(&mut self, output: &str) {
        let output = mem::take(&mut self.cut) + output;
        let mut rest = output.as_str();
        while let Some(symbol) = rest.chars().next() {
            let Some(len) = sequence_len(rest) else {
                rest.clone_into(&mut self.cut);
                return;
            };
            match symbol {
                ESCAPE => self.obey(&rest[1..len]),
                '\r' => self.column = 0,
                '\n' => self.next_row(),
                symbol if symbol.is_control() => {}
                symbol => self.put(symbol),
            }
            rest = &rest[len..];
        }
    }

    fn put(&mut self, symbol: char) {
        if self.column == COLUMNS {
            self.column = 0;
            self.next_row();
        }
        self.cells[self.row * COLUMNS + self.column] = symbol;
        self.column += 1;
    }

    fn next_row(&mut self) {
        if self.row + 1 < ROWS {
            self.row += 1;
            return;
        }
        self.cells.drain(..COLUMNS);
        self.cells.extend(repeat_n(' ', COLUMNS));
    }

    /// Of the text only what moves the cursor or clears, as nothing else changes it.
    fn obey(&mut self, sequence: &str) {
        if sequence.starts_with(RESUME_REPORT) {
            sequence.clone_into(&mut self.resume);
        }
        match sequence {
            SAVE_CURSOR => self.saved = (self.row, self.column),
            RESTORE_CURSOR => (self.row, self.column) = self.saved,
            _ => {}
        }
        let Some(sequence) = sequence.strip_prefix('[') else {
            return;
        };
        let (numbers, end) = sequence.split_at(sequence.len() - 1);
        if let Some(modes) = numbers.strip_prefix('?')
            && ["h", "l"].contains(&end)
        {
            return self.switch(modes, end == "h");
        }
        let mut numbers = numbers.split(';').map(|number| number.parse().ok());
        let mut number = || numbers.next().flatten().unwrap_or(1).max(1) - 1;
        let at = self.row * COLUMNS + self.column.min(COLUMNS - 1);
        match end {
            "H" => (self.row, self.column) = (number().min(ROWS - 1), number().min(COLUMNS - 1)),
            // New margins put it in the corner.
            "r" => (self.row, self.column) = (0, 0),
            "n" => self.is_asked = true,
            "J" => self.cells.fill(' '),
            "K" => self.cells[at..(self.row + 1) * COLUMNS].fill(' '),
            _ => {}
        }
    }

    fn switch(&mut self, modes: &str, is_on: bool) {
        for mode in modes.split(';').filter(|mode| !OF_A_FRAME.contains(mode)) {
            let mode = match OTHER_SCREEN.contains(&mode) {
                true => OTHER_SCREEN[0],
                false => mode,
            };
            if mode == ORIGIN {
                (self.row, self.column) = (0, 0);
            }
            match is_on {
                true => self.modes.insert(mode.to_owned()),
                false => self.modes.remove(mode),
            };
        }
    }
}

/// How many bytes the character or the whole sequence at the start of `text` takes. `None`
/// if there is more of it to come.
fn sequence_len(text: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    if first != ESCAPE {
        return Some(first.len_utf8());
    }
    let (_, kind) = chars.next()?;
    let end = match kind {
        '[' => chars.find(|(_, symbol)| ('@'..='~').contains(symbol))?,
        ']' | 'P' | '_' | '^' => {
            let mut last = kind;
            chars.find(|(_, symbol)| {
                let ends = *symbol == BELL || (last, *symbol) == (ESCAPE, '\\');
                last = *symbol;
                ends
            })?
        }
        '(' | ')' | '*' | '+' => chars.next()?,
        _ => return Some(ESCAPE.len_utf8() + kind.len_utf8()),
    };
    Some(end.0 + end.1.len_utf8())
}

type Shown = Arc<(Mutex<Screen>, Condvar)>;

/// A terminal with maki in it.
struct Tui {
    terminal: File,
    shown: Shown,
    maki: Child,
}

impl Tui {
    fn start(command: Command) -> Self {
        Self::start_reading(command, None)
    }

    /// With `input` in place of the terminal, as behind a pipe.
    fn start_reading(mut command: Command, input: Option<Stdio>) -> Self {
        let (terminal, end) = open_terminal();
        let streams = [&end; 3].map(|end| Stdio::from(end.try_clone().expect(NO_TERMINAL)));
        let [keys, output, errors] = streams;
        let input = input.unwrap_or(keys);
        command
            .env(TERM_VAR, TERM)
            .stdin(input)
            .stdout(output)
            .stderr(errors);
        // SAFETY: setsid and ioctl are async-signal-safe, so they are sound in pre_exec.
        unsafe {
            command.pre_exec(|| {
                setsid()?;
                libc::ioctl(libc::STDERR_FILENO, libc::TIOCSCTTY, 0);
                Ok(())
            });
        }
        let maki = command.spawn().expect(NOT_STARTED);
        let shown = Shown::new((Mutex::new(Screen::new()), Condvar::new()));
        let output = terminal.try_clone().expect(NO_TERMINAL);
        let screen = Arc::clone(&shown);
        thread::spawn(move || watch(output, &screen));
        Self {
            terminal,
            shown,
            maki,
        }
    }

    fn types(&mut self, keys: &str) {
        self.terminal.write_all(keys.as_bytes()).expect(NO_TERMINAL);
    }

    fn until(&self, what: &str, is: impl Fn(&Screen) -> bool) -> String {
        let (screen, changed) = &*self.shown;
        let screen = screen.lock().unwrap_or_else(PoisonError::into_inner);
        let (screen, waited) = changed
            .wait_timeout_while(screen, HANG_GUARD, |screen| !is(screen))
            .unwrap_or_else(PoisonError::into_inner);
        let text = screen.text();
        assert!(!waited.timed_out(), "{NEVER_SHOWN} {what}:\n{text}");
        text
    }

    fn shows(&self, text: &str) -> String {
        self.until(text, |screen| screen.text().contains(text))
    }

    /// Presses `key` until one does it, as some may not count yet.
    fn presses_until(&mut self, key: &str, what: &str, is: impl Fn(&Screen) -> bool) {
        let started = Instant::now();
        loop {
            self.types(key);
            let (screen, changed) = &*self.shown;
            let screen = screen.lock().unwrap_or_else(PoisonError::into_inner);
            let (screen, waited) = changed
                .wait_timeout_while(screen, NEXT_TRY, |screen| !is(screen))
                .unwrap_or_else(PoisonError::into_inner);
            if !waited.timed_out() {
                return;
            }
            let text = screen.text();
            assert!(
                started.elapsed() < HANG_GUARD,
                "{NEVER_SHOWN} {what}:\n{text}"
            );
        }
    }

    fn modes(&self) -> BTreeSet<String> {
        let screen = self.shown.0.lock().unwrap_or_else(PoisonError::into_inner);
        screen.modes.clone()
    }

    fn lacks(&self, text: &str) {
        self.until(&format!("no {text}"), |screen| {
            !screen.text().contains(text)
        });
    }

    /// The screen it left, once it is gone.
    fn exits(mut self) -> (String, ExitStatus) {
        let left = self.until(NEVER_ENDED, |screen| screen.ended);
        (left, self.maki.wait().expect(NEVER_ENDED))
    }

    /// The user closes the window in a run, whose spinner wakes the reader, which then lets go
    /// of the terminal too.
    fn closes(mut self) -> ExitStatus {
        let (screen, _) = &*self.shown;
        let mut screen = screen.lock().unwrap_or_else(PoisonError::into_inner);
        screen.is_closed = true;
        drop(screen);
        self.until(NEVER_ENDED, |screen| screen.ended);
        self.terminal = File::open(NULL).expect(NO_TERMINAL);
        let maki = &mut self.maki;
        let has_ended = poll(HANG_GUARD, || !matches!(maki.try_wait(), Ok(None)));
        assert!(has_ended, "{NEVER_ENDED}");
        self.maki.wait().expect(NEVER_ENDED)
    }
}

/// However the test ends, no maki stays.
impl Drop for Tui {
    fn drop(&mut self) {
        let _ = self.maki.kill();
        let _ = self.maki.wait();
    }
}

fn open_terminal() -> (File, OwnedFd) {
    let size = libc::winsize {
        ws_row: ROWS as u16,
        ws_col: COLUMNS as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (mut terminal, mut end) = (0, 0);
    // SAFETY: both fds are written before they are read, and null asks for the defaults.
    let opened = unsafe {
        libc::openpty(
            &raw mut terminal,
            &raw mut end,
            ptr::null_mut(),
            ptr::null(),
            &raw const size,
        )
    };
    assert_eq!(opened, 0, "{NO_TERMINAL}");
    // SAFETY: openpty just opened them, and nothing else owns them. A child must hold neither
    // but as its own streams, or the terminal never ends.
    unsafe {
        for fd in [terminal, end] {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        (File::from_raw_fd(terminal), OwnedFd::from_raw_fd(end))
    }
}

/// Ends with an error once the last process lets go of the terminal.
fn watch(mut output: File, shown: &Shown) {
    let (screen, changed) = &**shown;
    let mut bytes = Vec::new();
    let mut read = [0; 4096];
    loop {
        let len = output.read(&mut read).unwrap_or(0);
        bytes.extend_from_slice(&read[..len]);
        let whole = match str::from_utf8(&bytes) {
            Ok(text) => text.len(),
            Err(cut) => cut.valid_up_to(),
        };
        let mut screen = screen.lock().unwrap_or_else(PoisonError::into_inner);
        screen.write(&String::from_utf8_lossy(&bytes[..whole]));
        bytes.drain(..whole);
        if mem::take(&mut screen.is_asked) {
            let at = format!("{ESCAPE}[{};{}R", screen.row + 1, screen.column + 1);
            let _ = output.write_all(at.as_bytes());
        }
        let ended = len == 0 || screen.is_closed;
        screen.ended = ended;
        changed.notify_all();
        if ended {
            return;
        }
    }
}

/// Two terminals on one session. One goes through ssh, trusts the folder, loses its link in
/// a run and quits in the next. The other answers beside it and sees all of it.
#[test]
fn the_tui_runs_a_session_of_another_host() {
    let sandbox = Sandbox::new();
    let project = sandbox.cwd().join(PROJECT_DIR);
    let shipped = fs::create_dir(&project).and_then(|()| fs::write(project.join(PROJECT_INIT), ""));
    shipped.expect(NO_PROJECT);
    let [(second, opens_second), (third, opens_third)] = [gate(), gate()];
    let gated = |gate, answer| Turn::Gated {
        gate,
        then: Box::new(Turn::Text(answer)),
    };
    let provider = ScriptedProvider::start(vec![
        Turn::Text(FIRST_ANSWER),
        Turn::tool(
            CALL,
            BASH_TOOL,
            json!({"command": "echo hi", "description": "Say hi"}),
        ),
        gated(second, SECOND_ANSWER),
        gated(third, THIRD_ANSWER),
    ]);
    let remote = Remote::new(&sandbox, &provider);
    let maki = |target: &str, args: &[&str]| {
        let mut command = remote.command(&sandbox, &provider);
        command.args([REMOTE_FLAG, target]).args(args);
        Tui::start(command)
    };

    let mut far = maki(HOST, &["-m", MODEL]);
    far.shows(TRUST_KEYS);
    assert!(remote.hosts().is_empty(), "{STARTED_UNASKED}");
    far.types(YES);
    far.lacks(TRUST_KEYS);
    far.types(FIRST);
    far.types(ENTER);
    far.shows(FIRST_ANSWER);
    // The bar comes last in a frame, which one read may cut.
    far.shows(&format!("{HOST}:{}", sandbox.cwd().display()));

    let mut near = maki(LOCAL, &["-c"]);
    near.shows(FIRST_ANSWER);
    near.types(SECOND);
    near.types(ENTER);
    near.shows(ASKS);
    far.shows(ASKS);
    far.types(YES);
    near.lacks(ASKS);

    opens_second.await_request();
    for link in remote.links() {
        link.signal(Signal::TERM);
    }
    opens_second.open();
    near.shows(SECOND_ANSWER);
    far.shows(SECOND_ANSWER);

    far.types(THIRD);
    far.types(ENTER);
    opens_third.await_request();
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let resumes = format!("{RESUMES}{} -r ", sandbox.cwd().display());
    assert!(left.contains(&resumes), "{left}");
    let is_ssh = |args: &Vec<String>| args.iter().any(|arg| arg.ends_with(&format!("/{SSH}")));
    let stayed = processes_under(sandbox.home());
    let stayed: Vec<_> = stayed.iter().filter(|(_, args)| is_ssh(args)).collect();
    assert!(stayed.is_empty(), "{SSH_STAYED}: {stayed:?}");

    opens_third.open();
    near.shows(THIRD_ANSWER);
    let pid = Pid::from_child(&near.maki);
    kill_process(pid, Signal::HUP).expect(NEVER_ENDED);
    let (left, status) = near.exits();
    assert_eq!(
        (status.code(), status.signal()),
        (Some(HUNG_UP), None),
        "{left}"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), MODEL_REQUESTS, "{requests:#?}");
    assert_append_only(&requests);
}

/// The home there is the one here, but only what ssh gets is read there.
#[test_case("box:other", None ; "from_the_home_there")]
#[test_case("box:~/other", None ; "with_a_tilde_no_shell_reads")]
#[test_case(HOST, Some(OTHER_FOLDER) ; "the_same_under_the_home_there")]
#[test_case("local:../home/other", None ; "from_here_on_this_machine")]
fn a_session_works_in_the_folder_of_the_target(target: &str, here: Option<&str>) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let other = sandbox.home().join(OTHER_FOLDER);
    fs::create_dir(&other).expect(NO_PROJECT);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, target, "-m", MODEL]);
    if let Some(here) = here {
        command.current_dir(sandbox.home().join(here));
    }
    let mut far = Tui::start(command);
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);

    far.types(EXIT_LINE);

    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let resumes = format!(":{} -r ", other.display());
    assert!(left.contains(&resumes), "{left}");
}

/// The key is only in the env the container was started with, and the image names a shell
/// whose login does not have it. A host that the exec left behind has the next one join it.
#[test_case("docker", "" ; "in_the_workdir")]
#[test_case("podman", "@" ; "in_a_named_folder")]
fn a_session_runs_in_a_container(engine: &str, folder: &str) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let other = sandbox.home().join(OTHER_FOLDER);
    fs::create_dir(&other).expect(NO_PROJECT);
    let workdir = match folder.is_empty() {
        true => other.as_path(),
        false => sandbox.home(),
    };
    remote.is_a_container(workdir);
    let there = other.display().to_string();
    let maki = |target: &str, args: &[&str]| {
        let mut command = remote.command(&sandbox, &provider);
        command.args([REMOTE_FLAG, target]).args(args);
        Tui::start(command)
    };
    let target = format!("{engine}://{HOST}{}", folder.replace('@', &there));
    let mut far = maki(&target, &["-m", MODEL]);
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let resumes = format!("maki --remote {engine}://{HOST}{there}");
    assert!(left.contains(&format!("{resumes} -r ")), "{left}");
    let hosts = remote.hosts();
    assert_eq!(hosts.len(), 1, "{NOT_ONE_HOST}");

    maki(&format!("{engine}://{HOST}{there}"), &["-c"]).shows(FIRST_ANSWER);

    assert_eq!(remote.hosts(), hosts, "{NOT_ONE_HOST}");
}

/// By the link the listener prints. The secret shows up on no terminal but its own.
#[test]
fn a_port_asks_for_its_secret_once() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let maki = |args: &[&str]| {
        let mut command = remote.command(&sandbox, &provider);
        command.args(args);
        command
    };
    let mut listener = maki(&LISTEN_ARGS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect(NOT_STARTED);
    let invitation = BufReader::new(listener.stdout.take().expect(NOT_STARTED));
    let target = invitation
        .lines()
        .map_while(Result::ok)
        .find_map(|line| Some(line.trim().strip_prefix(INVITES)?.to_owned()));
    let target = target.expect(NO_INVITATION);
    let shown = maki(&SECRET_ARGS).output().expect(NOT_STARTED);
    let secret = String::from_utf8_lossy(&shown.stdout).trim().to_owned();

    let mut far = Tui::start(maki(&[REMOTE_FLAG, &target, "-m", MODEL]));
    far.shows(ASKS_FOR_SECRET);
    far.types(&format!("{secret}{ENTER}"));
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    assert!(left.contains(&format!("{INVITES}{target} -r ")), "{left}");
    assert!(!left.contains(&secret), "{left}");

    Tui::start(maki(&[REMOTE_FLAG, &target, "-c"])).shows(FIRST_ANSWER);

    listener.kill().expect(NEVER_ENDED);
    listener.wait().expect(NEVER_ENDED);
}

/// From another folder than the one it was opened from.
#[test]
fn remote_alone_opens_the_last_target() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    fs::create_dir(sandbox.home().join(OTHER_FOLDER)).expect(NO_PROJECT);
    let maki = |args: &[&str]| {
        let mut command = remote.command(&sandbox, &provider);
        command.arg(REMOTE_FLAG).args(args);
        command
    };
    let refused = maki(&[]).output().expect(NOT_STARTED);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{said}");
    assert!(said.contains(NO_LAST_TARGET), "{said}");
    let mut far = Tui::start(maki(&["box:other", "-m", MODEL]));
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");

    Tui::start(maki(&["-c"])).shows(FIRST_ANSWER);
}

/// The file would keep the host from starting. The redial has no terminal, so nothing asks
/// there either.
#[test_case(Some(NOT_NOW) ; "not_now")]
#[test_case(None ; "with_no_terminal_to_ask_on")]
fn a_folder_without_a_yes_loads_nothing_and_says_so(answer: Option<&str>) {
    let sandbox = Sandbox::new();
    let project = sandbox.cwd().join(PROJECT_DIR);
    let shipped =
        fs::create_dir(&project).and_then(|()| fs::write(project.join(PROJECT_INIT), BROKEN_INIT));
    shipped.expect(NO_PROJECT);
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, HOST, "-m", MODEL]);
    let mut far = match answer {
        Some(_) => Tui::start(command),
        None => Tui::start_reading(command, Some(Stdio::null())),
    };
    if let Some(answer) = answer {
        // Typed ahead of the card, so it answers nothing.
        far.types(YES);
        far.shows(TRUST_KEYS);
        far.types(answer);
    }

    far.shows(HOW_TO_TRUST);
    far.types(FIRST);
    far.types(ENTER);
    far.shows(FIRST_ANSWER);
}

/// What the refusal names is typed as it stands.
#[test]
fn a_session_that_a_host_has_names_the_way_there() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, LOCAL, "-m", MODEL]);
    let mut there = Tui::start(command);
    there.shows(READY);
    there.types(&format!("{FIRST}{ENTER}"));
    there.shows(FIRST_ANSWER);
    let is_saved = || sandbox.has_saved(FIRST_ANSWER);
    assert!(poll(HANG_GUARD, is_saved), "{NOT_SAVED}");
    let (session, _) = sandbox.session().expect(NOT_SAVED);

    let elsewhere = sandbox.home().join(OTHER_FOLDER);
    fs::create_dir(&elsewhere).expect(NO_PROJECT);
    let mut here = remote.command(&sandbox, &provider);
    here.current_dir(&elsewhere)
        .args(["-m", MODEL, "-r", &session]);
    let refused = here.output().expect(NOT_STARTED);

    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{said}");
    let way = said.lines().find(|line| line.contains(REMOTE_FLAG));
    let (way, _) = way
        .and_then(|way| way.trim().split_once("  "))
        .expect(NO_WAY);
    let words = shell_words::split(way).expect(NO_WAY);
    let mut typed = remote.command(&sandbox, &provider);
    typed.current_dir(&elsewhere).args(&words[1..]);
    Tui::start(typed).shows(FIRST_ANSWER);
}

/// Before the host told any message of the session.
#[test]
fn a_quit_right_behind_the_first_prompt_says_how_to_come_back() {
    let sandbox = Sandbox::new();
    let (held, _keeper) = gate();
    let provider = ScriptedProvider::start(vec![Turn::Gated {
        gate: held,
        then: Box::new(Turn::Text(FIRST_ANSWER)),
    }]);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, HOST, "-m", MODEL]);
    let mut far = Tui::start(command);
    far.shows(READY);

    far.types(&format!("{FIRST}{ENTER}{EXIT_LINE}"));

    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    assert!(left.contains(RESUMES), "{left}");
}

/// A hostile host can ask for a password on the plain terminal, and would get it as a draft.
#[test]
fn what_was_typed_ahead_of_the_tui_goes_nowhere() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let gate = remote.waits_at_the_banner();
    let mut command = remote.command(&sandbox, &provider);
    command
        .args([REMOTE_FLAG, HOST, "-m", MODEL])
        .env(COLORS.0, COLORS.1);
    let mut far = Tui::start(command);
    far.shows(&format!("{HOST}: {BANNER}"));
    far.types(TYPED_AHEAD);
    // Its echo, so the terminal has it.
    far.shows(TYPED_AHEAD);
    fs::write(gate, "\n").expect(NO_TERMINAL);

    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);

    let asked = provider.requests()[0].to_string();
    assert!(asked.contains(FIRST), "{asked}");
    assert!(!asked.contains(TYPED_AHEAD), "{asked}");
}

/// Nobody asks for anything on the way to a host of this machine, as in a plain maki.
#[test]
fn what_was_typed_ahead_here_is_in_the_input() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command
        .args([REMOTE_FLAG, LOCAL, "-m", MODEL])
        .env(COLORS.0, COLORS.1);
    let mut far = Tui::start(command);
    far.types(TYPED_AHEAD);
    far.shows(READY);
    far.types(ENTER);
    far.shows(FIRST_ANSWER);

    let asked = provider.requests()[0].to_string();
    assert!(asked.contains(TYPED_AHEAD), "{asked}");
}

/// As the first thing its first tab does.
#[test]
fn a_bare_resume_opens_the_list_of_the_host() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let maki = |args: &[&str]| {
        let mut command = remote.command(&sandbox, &provider);
        command.args([REMOTE_FLAG, LOCAL]).args(args);
        Tui::start(command)
    };
    let mut first = maki(&["-m", MODEL]);
    first.shows(READY);
    first.types(&format!("{FIRST}{ENTER}"));
    first.shows(FIRST_ANSWER);
    first.types(EXIT_LINE);
    let (left, status) = first.exits();
    assert!(status.success(), "{status}: {left}");

    let mut again = maki(&["-r"]);
    again.shows(LIST_THERE);
    again.shows(FIRST);
    again.types(NO_TITLE);

    again.lacks(FIRST);
    again.shows(LIST_THERE);
}

/// A maki with its host in the same process. What came of the answer is on disk, as after a
/// quit. But a terminal that restarts still knows how to open the session again.
#[test_case(Some(Signal::HUP), HUNG_UP ; "hung_up")]
#[test_case(Some(Signal::TERM), TERMINATED ; "terminated")]
#[test_case(None, HUNG_UP ; "its_terminal_closed")]
fn a_run_that_a_signal_cuts_is_saved(signal: Option<Signal>, code: i32) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Stall(CUT_ANSWER)]);
    let mut command = sandbox.command(&provider);
    command
        .args(["-m", MODEL])
        .env(RESUME_TOKEN.0, RESUME_TOKEN.1);
    let mut here = Tui::start(command);
    here.shows(READY);
    here.types(&format!("{FIRST}{ENTER}"));
    here.shows(CUT_ANSWER);
    let shown = Arc::clone(&here.shown);

    let status = match signal {
        Some(signal) => {
            kill_process(Pid::from_child(&here.maki), signal).expect(NEVER_ENDED);
            here.exits().1
        }
        None => here.closes(),
    };

    assert_eq!((status.code(), status.signal()), (Some(code), None));
    sandbox.assert_saved(&[FIRST, CUT_ANSWER]);
    let screen = shown.0.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(screen.resume.contains(RESUME_COMMAND), "{}", screen.resume);
}

#[test]
fn a_login_cut_short_leaves_the_echo_on() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let remote = Remote::new(&sandbox, &provider);
    remote.asks_for_a_password(PASSWORD);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, HOST]);
    let far = Tui::start(command);
    let terminal = far.terminal.try_clone().expect(NO_TERMINAL);
    let echoes = || {
        let modes = tcgetattr(&terminal).expect(NO_TERMINAL);
        modes.local_modes.contains(LocalModes::ECHO)
    };
    far.shows(PASSWORD);
    assert!(!echoes());

    kill_process(Pid::from_child(&far.maki), Signal::TERM).expect(NEVER_ENDED);

    let (left, status) = far.exits();
    assert_eq!(status.code(), Some(TERMINATED), "{left}");
    assert!(echoes(), "{left}");
}

/// The next host has the session file, and the input what was typed since. One that is told to
/// stop saves first, and one that is killed leaves its socket and its lock file.
#[test_case(Signal::TERM ; "that_was_stopped")]
#[test_case(Signal::KILL ; "that_was_killed")]
fn a_host_comes_back(signal: Signal) {
    let sandbox = Sandbox::new();
    let provider =
        ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER), Turn::Text(SECOND_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, HOST, "-m", MODEL]);
    let mut far = Tui::start(command);
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);

    let hosts = remote.hosts();
    assert_eq!(hosts.len(), 1);
    // Within a second (decision 36), which a kill may not wait for.
    let is_saved = poll(HANG_GUARD, || sandbox.has_saved(FIRST_ANSWER));
    assert!(is_saved, "{NOT_SAVED}");
    kill_process(hosts[0], signal).expect(NEVER_ENDED);
    // One on its way out may still take the prompt.
    remote.outlives(&hosts);
    far.types(&format!("{SECOND}{ENTER}"));

    far.shows(CUT_OFF);
    far.types(ENTER);
    far.shows(SECOND_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_append_only(&requests);
}

/// A session on a host, once its first answer is on disk.
fn answered(mut command: Command) -> Tui {
    command.args([REMOTE_FLAG, HOST, "-m", MODEL]);
    let mut far = Tui::start(command);
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);
    far
}

fn until_on_disk(sandbox: &Sandbox) {
    let is_saved = poll(HANG_GUARD, || sandbox.has_saved(FIRST_ANSWER));
    assert!(is_saved, "{NOT_SAVED}");
}

/// The next host reads the config and the plugins anew.
#[test]
fn a_remote_reload_gets_a_new_host_and_the_same_session() {
    let sandbox = Sandbox::new();
    let provider =
        ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER), Turn::Text(SECOND_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut far = answered(remote.command(&sandbox, &provider));
    until_on_disk(&sandbox);
    let hosts = remote.hosts();

    far.types(RELOAD_LINE);

    far.shows(CUT_OFF);
    remote.outlives(&hosts);
    assert_eq!(remote.hosts().len(), 1, "{NOT_ONE_HOST}");
    far.types(&format!("{SECOND}{ENTER}"));
    far.shows(SECOND_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_append_only(&requests);
}

/// Another terminal has a run there, which goes on.
#[test]
fn a_remote_reload_waits_for_no_work_of_others() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Stall(CUT_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let maki = |target: &str| {
        let mut command = remote.command(&sandbox, &provider);
        command.args([REMOTE_FLAG, target, "-m", MODEL]);
        let tui = Tui::start(command);
        tui.shows(READY);
        tui
    };
    let mut near = maki(LOCAL);
    near.types(&format!("{FIRST}{ENTER}"));
    near.shows(CUT_ANSWER);
    let mut far = maki(HOST);
    let hosts = remote.hosts();

    far.types(RELOAD_LINE);

    far.shows(&format!("{NOT_RELOADED} on: {FIRST}"));
    far.types(FORCED_RELOAD_LINE);
    far.shows(STOPS_A_HOST);
    assert_eq!(remote.hosts(), hosts, "{ENDED_FOR_ONE}");
}

/// The link drops while the user types, and ssh takes no login without a password any more.
fn refused(remote: &Remote, far: &mut Tui) {
    far.types(SECOND);
    far.shows(SECOND);
    remote.refuses_each_login();
    for link in remote.links() {
        link.signal(Signal::TERM);
    }
    far.shows(CONNECT_AGAIN);
    remote.takes_a_password(PASSWORD);
    far.types(ENTER);
    far.shows(PASSWORD);
}

/// The password goes to ssh alone, and the prompt runs once the user says so.
#[test]
fn a_refused_redial_asks_on_the_plain_terminal_and_keeps_the_box() {
    let sandbox = Sandbox::new();
    let provider =
        ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER), Turn::Text(SECOND_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut far = answered(remote.command(&sandbox, &provider));
    let hosts = remote.hosts();
    refused(&remote, &mut far);

    far.types(&format!("{TYPED_AHEAD}{ENTER}"));

    far.lacks(PASSWORD);
    far.shows(SECOND);
    far.shows(FIRST_ANSWER);
    // The bar comes last in a frame.
    let text = far.shows(READY);
    assert!(!text.contains(TYPED_AHEAD), "{LEAKED}: {text}");
    assert_eq!(text.matches(SECOND).count(), 1, "{text}");
    assert_eq!(provider.requests().len(), 1, "{RAN_UNASKED}");
    assert_eq!(remote.hosts(), hosts, "{NOT_ONE_HOST}");
    far.types(ENTER);
    far.shows(SECOND_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let asked = requests[1].to_string();
    assert!(!asked.contains(TYPED_AHEAD), "{LEAKED}: {asked}");
}

/// Nobody opens the session again for him then, so the terminal says what it takes.
#[test]
fn a_login_given_up_says_what_waited() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut far = answered(remote.command(&sandbox, &provider));
    let terminal = far.terminal.try_clone().expect(NO_TERMINAL);
    refused(&remote, &mut far);

    far.types(CTRL_C);

    let (left, status) = far.exits();
    assert_eq!(status.code(), Some(INTERRUPTED), "{left}");
    assert!(left.contains(&format!("{UNSENT}{SECOND}")), "{left}");
    assert!(left.contains(RESUMES), "{left}");
    let modes = tcgetattr(&terminal).expect(NO_TERMINAL);
    assert!(modes.local_modes.contains(LocalModes::ECHO), "{left}");
}

/// A folder that is not there changes nothing, and the next one is from the home there.
#[test]
fn cd_moves_the_session_to_the_host_of_the_other_folder() {
    let sandbox = Sandbox::new();
    let provider =
        ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER), Turn::Text(SECOND_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let other = sandbox.home().join(OTHER_FOLDER);
    fs::create_dir(&other).expect(NO_PROJECT);
    let mut far = answered(remote.command(&sandbox, &provider));
    until_on_disk(&sandbox);

    let wrong = format!("/cd {NO_TITLE}");
    far.types(&format!("{wrong}{ENTER}"));
    far.shows(&format!("{wrong}: "));
    far.types(&ESCAPE.to_string());
    far.lacks(&format!("{wrong}: "));
    far.shows(FIRST_ANSWER);
    far.types(&format!("/cd ~/{OTHER_FOLDER}{ENTER}"));

    far.shows(&format!("{HOST}:~/{OTHER_FOLDER}"));
    far.types(&format!("{SECOND}{ENTER}"));
    far.shows(SECOND_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let resumes = format!(":{} -r ", other.display());
    assert!(left.contains(&resumes), "{left}");
    let requests = provider.requests();
    let asked = requests.last().map(ToString::to_string).unwrap_or_default();
    assert!(asked.contains(FIRST_ANSWER), "{asked}");
    assert!(sandbox.session().is_some(), "{NOT_SAVED}");
}

/// The host dies in a run, with a prompt behind it. The next one has the prompt of that run in
/// the file, which the user goes on from. The one that waited stands in the input, and runs
/// once he presses Enter.
#[test]
fn a_prompt_that_waits_is_in_the_input_on_the_next_host() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![
        Turn::Text(FIRST_ANSWER),
        Turn::Stall(CUT_ANSWER),
        Turn::Text(THIRD_ANSWER),
    ]);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, HOST, "-m", MODEL]);
    let mut far = Tui::start(command);
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);
    far.types(&format!("{SECOND}{ENTER}"));
    far.shows(CUT_ANSWER);
    far.types(&format!("{THIRD}{ENTER}"));
    far.shows(THIRD);
    for said in [SECOND, THIRD] {
        assert!(poll(HANG_GUARD, || sandbox.has_saved(said)), "{NOT_SAVED}");
    }

    kill_process(remote.hosts()[0], Signal::KILL).expect(NEVER_ENDED);

    let text = far.shows(CUT_OFF);
    assert_eq!(text.matches(THIRD).count(), 1, "{text}");
    assert_eq!(provider.requests().len(), 2, "{RAN_UNASKED}");
    far.types(ENTER);
    far.shows(THIRD_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let mut again = remote.command(&sandbox, &provider);
    again.args([REMOTE_FLAG, HOST, "-c"]);
    let mut again = Tui::start(again);
    again.shows(THIRD_ANSWER);
    // The bar comes last in a frame, so the input is drawn by then.
    let text = again.shows(READY);
    assert_eq!(text.matches(THIRD).count(), 1, "{IN_THE_INPUT}: {text}");
    again.types(EXIT_LINE);
    let (left, status) = again.exits();
    assert!(status.success(), "{status}: {left}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    for said in [SECOND, THIRD] {
        let last = requests[2].to_string();
        assert_eq!(last.matches(said).count(), 1, "{last}");
    }
}

/// No answer came yet, and the file has the prompt all the same. As with every run that a dead
/// host cut, the user goes on from there.
#[test]
fn a_new_session_outlives_its_host_before_the_first_answer() {
    let sandbox = Sandbox::new();
    let provider =
        ScriptedProvider::start(vec![Turn::Stall(CUT_ANSWER), Turn::Text(SECOND_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, HOST, "-m", MODEL]);
    let mut far = Tui::start(command);
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(CUT_ANSWER);
    assert!(poll(HANG_GUARD, || sandbox.has_saved(FIRST)), "{NOT_SAVED}");

    kill_process(remote.hosts()[0], Signal::KILL).expect(NEVER_ENDED);

    far.shows(CUT_OFF);
    far.types(&format!("{SECOND}{ENTER}"));
    far.shows(SECOND_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    for said in [FIRST, SECOND] {
        let last = requests[1].to_string();
        assert_eq!(last.matches(said).count(), 1, "{last}");
    }
}

/// The shell is in the folder of the session, leaves everything on, and then the chat is as it
/// was and takes the next prompt.
#[test]
fn a_shell_of_the_host_answers_and_the_chat_comes_back() {
    let sandbox = Sandbox::new();
    let provider =
        ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER), Turn::Text(SECOND_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut far = answered(remote.command(&sandbox, &provider));
    let modes = far.modes();

    far.types(TERMINAL_LINE);
    far.shows(COMES_BACK);
    far.types(SUM);
    far.shows(SUMMED);
    far.types("pwd\r");
    far.shows(&format!("\n{}\n", sandbox.cwd().display()));
    far.types(&format!("{BREAKS}{ENTER}"));
    far.types(LEAVE_SHELL);

    far.lacks(SUMMED);
    far.shows(FIRST_ANSWER);
    far.shows(READY);
    assert_eq!(far.modes(), modes, "{LEFT_ON}");
    far.types(SECOND);
    // One right behind the shell may still be for that, so it sends nothing.
    far.presses_until(ENTER, SECOND_ANSWER, |screen| {
        screen.text().contains(SECOND_ANSWER)
    });
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let asked = requests[1].to_string();
    assert!(!asked.contains(SUMMED), "{LEAKED}: {asked}");
}

/// He types on as his shell ends, by itself or with its host, here a password and its Enter.
#[test_case(None ; "by_itself")]
#[test_case(Some(Signal::TERM) ; "with_a_host_that_was_stopped")]
#[test_case(Some(Signal::KILL) ; "with_a_host_that_was_killed")]
fn what_he_types_as_his_shell_ends_never_reaches_the_chat(host_dies: Option<Signal>) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut far = answered(remote.command(&sandbox, &provider));
    until_on_disk(&sandbox);
    let modes = far.modes();
    far.types(TERMINAL_LINE);
    far.shows(COMES_BACK);

    match host_dies {
        None => far.types(FAIL_SHELL),
        Some(signal) => {
            far.types(HALF_TYPED);
            far.shows(HALF_TYPED);
            kill_process(remote.hosts()[0], signal).expect(NEVER_ENDED);
        }
    }
    let text = far.shows(BACK_BY_ENTER);
    assert!(
        text.find(COMES_BACK) < text.find(BACK_BY_ENTER),
        "{OVERWRITTEN}: {text}"
    );
    far.types(&format!("{TYPED_AHEAD}{ENTER}"));

    far.presses_until(ENTER, "the chat", |screen| screen.modes == modes);
    if host_dies.is_some() {
        far.shows(CUT_OFF);
    }
    far.shows(FIRST_ANSWER);
    let text = far.shows(READY);
    assert!(!text.contains(HALF_TYPED), "{LEAKED}: {text}");
    assert_eq!(provider.requests().len(), 1, "{LEAKED}");
}

/// The run goes on while he is in a shell. What it asks waits for him, and a `y` that he typed for
/// the shell is no answer.
#[test]
fn what_the_model_asks_during_a_shell_waits_for_the_user() {
    let sandbox = Sandbox::new();
    let (call, calls) = gate();
    let input = json!({"command": "echo hi", "description": "Say hi"});
    let provider = ScriptedProvider::start(vec![
        Turn::Gated {
            gate: call,
            then: Box::new(Turn::tool(CALL, BASH_TOOL, input)),
        },
        Turn::Text(SECOND_ANSWER),
    ]);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, HOST, "-m", MODEL]);
    let mut far = Tui::start(command);
    far.shows(READY);
    far.types(&format!("{SECOND}{ENTER}"));
    calls.await_request();
    far.types(TERMINAL_LINE);
    far.shows(COMES_BACK);

    calls.open();
    far.types(&format!("{LEAVE_SHELL}{YES}"));
    far.shows(BACK_BY_ENTER);

    far.presses_until(ENTER, ASKS, |screen| screen.text().contains(ASKS));
    assert_eq!(provider.requests().len(), 1, "{LEAKED}");
    far.presses_until(YES, SECOND_ANSWER, |screen| {
        screen.text().contains(SECOND_ANSWER)
    });
}

/// The window of the user closes, or its maki is killed, with the shell still at its prompt.
#[test_case(Signal::HUP ; "hung_up")]
#[test_case(Signal::KILL ; "killed")]
fn no_shell_outlives_its_tui(signal: Signal) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let mut far = answered(remote.command(&sandbox, &provider));
    far.types(TERMINAL_LINE);
    far.shows(COMES_BACK);
    far.types(SUM);
    far.shows(SUMMED);
    let shells = || {
        let running = processes_under(sandbox.home()).into_iter();
        running
            .filter(|(_, args)| args.ends_with(&LOGIN_SHELL.map(String::from)))
            .count()
    };
    assert_eq!(shells(), 1);

    kill_process(Pid::from_child(&far.maki), signal).expect(NEVER_ENDED);

    assert!(poll(HANG_GUARD, || shells() == 0), "{SHELL_STAYED}");
}

/// As on a machine that was set up just now. What he sent is not lost.
#[test]
fn a_host_without_a_login_starts_and_says_so() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let remote = Remote::new(&sandbox, &provider);
    let profile = sandbox.home().join(PROFILE);
    let exports = fs::read_to_string(&profile).expect(NO_HOST);
    let exports = exports.lines().filter(|line| !line.starts_with(KEY_LINE));
    let exports: Vec<&str> = exports.collect();
    fs::write(&profile, exports.join("\n")).expect(NO_HOST);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, HOST]);
    let mut far = Tui::start(command);

    let said = far.shows(LOGIN_COMMAND);
    assert!(said.contains("no model"), "{said}");
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));

    let text = far.until("the answer", |screen| {
        screen.text().matches(LOGIN_COMMAND).count() > 1
    });
    assert!(text.contains(FIRST), "{text}");
    assert!(provider.requests().is_empty(), "{text}");
}

fn place(sandbox: &Sandbox) -> Place {
    let state = StateDir::from_path(sandbox.home().join(STATE));
    Place::of(&state, sandbox.cwd()).expect(NO_HOST)
}

/// The lock file as a build from before the hash of the wire writes it.
fn older_record(sandbox: &Sandbox, pid: impl Display) -> String {
    format!("{pid}\n{}", sandbox.cwd().display())
}

/// Has the folder of the sandbox as a host of an older build does that is at work, until what
/// it returns is dropped.
fn older_host(sandbox: &Sandbox) -> File {
    let place = place(sandbox);
    let socket = place.socket();
    DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(socket.parent().expect(NO_HOST))
        .expect(NO_HOST);
    let mut lock = File::create(socket.with_extension(LOCK_EXTENSION)).expect(NO_HOST);
    lock.lock().expect(NO_HOST);
    let record = older_record(sandbox, NO_PID);
    lock.write_all(record.as_bytes()).expect(NO_HOST);
    let listener = UnixListener::bind(socket).expect(NO_HOST);
    fs::set_permissions(socket, Permissions::from_mode(SOCKET_MODE)).expect(NO_HOST);
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            thread::spawn(move || answer_as_older(client));
        }
    });
    lock
}

fn answer_as_older(mut client: UnixStream) {
    let asked = BufReader::new(client.try_clone().expect(NO_HOST));
    let _ = writeln!(client);
    for line in asked.lines().map_while(Result::ok) {
        let asked: Value = serde_json::from_str(&line).expect(NO_HOST);
        let result = match asked["method"] == HOST_STATUS {
            true => json!({
                "pid": NO_PID, "version": OLDER_VERSION, "folder": "/", "sessions": 1,
                "is_busy": true,
            }),
            false => json!({
                "protocolVersion": 2,
                "info": {"name": "maki", "version": OLDER_VERSION},
                "capabilities": {"_meta": {"sh.maki/session_api": 1}},
            }),
        };
        let answer = json!({"jsonrpc": "2.0", "id": asked["id"], "result": result});
        let _ = writeln!(client, "{answer}");
    }
}

/// On the plain terminal, with each command as he types it.
#[test_case(HOST, &["ssh -t box '{maki} update'", "ssh -t box '{maki} --remote local:@'", "ssh box '{maki} serve stop @'"] ; "over_ssh")]
#[test_case(LOCAL, &["maki serve stop @"] ; "on_this_machine")]
fn a_host_of_another_wire_at_work_is_refused(target: &str, ways_out: &[&str]) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let remote = Remote::new(&sandbox, &provider);
    let _older = older_host(&sandbox);
    let mut command = remote.command(&sandbox, &provider);
    command.args([REMOTE_FLAG, target]);

    let refused = command.output().expect(NOT_STARTED);

    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{said}");
    for version in [OLDER_VERSION, env!("CARGO_PKG_VERSION")] {
        assert!(said.contains(version), "{said}");
    }
    let folder = sandbox.cwd().display().to_string();
    for way in ways_out {
        let way = way.replace('@', &folder);
        let way = way.replace(THERE_PLACEHOLDER, MAKI_THERE);
        assert!(said.lines().any(|line| line.trim() == way), "{way}: {said}");
    }
    assert!(remote.hosts().is_empty(), "{NOT_ONE_HOST}");
}

/// After an update the next client gets a host of its own wire, and the session goes on there.
#[test]
fn an_idle_host_of_another_wire_is_replaced() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(FIRST_ANSWER)]);
    let remote = Remote::new(&sandbox, &provider);
    let maki = |args: &[&str]| {
        let mut command = remote.command(&sandbox, &provider);
        command.args([REMOTE_FLAG, HOST]).args(args);
        Tui::start(command)
    };
    let mut far = maki(&["-m", MODEL]);
    far.shows(READY);
    far.types(&format!("{FIRST}{ENTER}"));
    far.shows(FIRST_ANSWER);
    far.types(EXIT_LINE);
    let (left, status) = far.exits();
    assert!(status.success(), "{status}: {left}");
    let hosts = remote.hosts();
    assert_eq!(hosts.len(), 1, "{NOT_ONE_HOST}");
    let record = older_record(&sandbox, hosts[0].as_raw_nonzero());
    let lock = place(&sandbox).socket().with_extension(LOCK_EXTENSION);
    fs::write(lock, record).expect(NO_HOST);

    maki(&["-c"]).shows(FIRST_ANSWER);

    remote.outlives(&hosts);
    assert_eq!(remote.hosts().len(), 1, "{NOT_ONE_HOST}");
}
