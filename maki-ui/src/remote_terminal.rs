//! A terminal of the host in place of the screen, as the user asked for by `/terminal` or
//! `/login`. What it prints reaches the real terminal as it is, and what is typed reaches it the
//! same way, Ctrl+C and Ctrl+Z too. Only `~.` behind an Enter stays here, which gets him
//! out of one that hangs. Then the screen comes back, whatever was left on in there.
//!
//! A terminal can end while he types, and a key that was for the shell must not answer a prompt
//! of the chat or go to the model. So unless he left by himself, he is told, and all is dropped
//! until he presses Enter.

#[cfg(unix)]
pub(crate) use unix::show;

#[cfg(not(unix))]
use {
    crate::app::ByUser,
    crate::backend::Tui,
    maki_protocol::{SessionApi, SubscriptionId, TerminalProgram},
};

/// No host has one here, and there is no host elsewhere either.
#[cfg(not(unix))]
pub(crate) async fn show(
    _terminal: &mut Tui,
    _host: &dyn SessionApi,
    _client: &SubscriptionId,
    _program: TerminalProgram,
    _by_user: ByUser,
    _stop: impl AsyncFn(),
) -> Result<i32, String> {
    Err("not on Windows".into())
}

#[cfg(unix)]
mod unix {
    use std::env;
    use std::future::pending;
    use std::io::{self, Write, stdout};
    use std::mem;
    use std::os::fd::OwnedFd;
    use std::time::Duration;

    use crossterm::event;
    use crossterm::terminal::{enable_raw_mode, size};
    use maki_protocol::{
        ApiError, Bytes, OpenTerminal, SessionApi, SubscriptionId, Terminal, TerminalInput,
        TerminalOutput, TerminalProgram, TerminalSize, plain_line,
    };
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::read;
    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;
    use tokio::signal::unix::{Signal, SignalKind, signal};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio::time::{Instant, timeout};

    use crate::app::ByUser;
    use crate::backend::Tui;
    use crate::{terminal, tty_probe};

    const TERM_VAR: &str = "TERM";
    const DEFAULT_TERM: &str = "xterm-256color";
    /// What one read takes, which is as much as the host prints at once.
    const KEYS: usize = 4096;
    const NOW: Timespec = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    /// The reader of the screen lets go of the terminal within this, and a late answer of the
    /// terminal to a program is here.
    const SETTLES: Duration = Duration::from_millis(20);
    /// An Enter this soon behind another key ends a line for the shell, or is part of a paste.
    const PAUSE: Duration = Duration::from_millis(500);
    const ENTER: u8 = b'\r';
    const NEWLINE: u8 = b'\n';
    /// Ctrl+D, which ends a shell like `exit`.
    const END_OF_INPUT: u8 = 4;
    const ESCAPE: u8 = b'~';
    const LEAVE: u8 = b'.';
    const COMES_BACK: &str = "maki: a shell where the session runs. `exit` goes back to the chat";
    const SIGNS_IN: &str = "maki: a login where the session runs";
    const WAY_OUT: &str = "If it hangs, press Enter and type ~.";
    const NO_TERMINAL: &str = "there is no terminal to type in";
    const NOT_WATCHED: &str = "maki cannot read the keys here, as its stdin is no terminal";
    const LEFT: &str = "you left it with ~.";
    const STOPPED: &str = "maki was told to stop";
    /// Turns off what a program leaves on that died, or whose link did. What maki itself needs is
    /// turned on behind this.
    const CLEAN_UP: &str = concat!(
        // The end of a string that was cut, and of a frame.
        "\x1b\\\x1b[?2026l",
        // The keyboard modes of both screens, and the other screen. Not by 1049, which would
        // move the cursor to where it was before the shell.
        "\x1b[<99u\x1b[?1047l\x1b[<99u\x1b[>4m\x1b[?9001l",
        // Origin and margins, which put the cursor in the corner, so it is saved around them. That
        // can turn an origin on again, which does nothing without margins. Wrap, a locked
        // keyboard, insert, two characters for an Enter, and the modes of the cursor keys and the
        // keypad.
        "\x1b7\x1b[?6l\x1b[?69l\x1b[r\x1b8\x1b[?7h\x1b[2l\x1b[4l\x1b[20l\x1b[?1l\x1b>",
        // The character sets, the colors and a link.
        "\x1b(B\x1b)B\x1b*B\x1b+B\x0f\x1b[0m\x1b[?5l\x1b]8;;\x1b\\",
        // The palette, the colors of text, background and cursor, and the shape of that.
        "\x1b]104\x1b\\\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\\x1b[0 q",
        // Mouse, focus, paste, and reports of the size and the colors.
        "\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l",
        "\x1b[?1016l\x1b[?1004l\x1b[?2004l\x1b[?2048l\x1b[?2031l",
        "\x1b[?25h",
    );

    /// Returns the exit code, or why there is none, in plain words. Nobody but the user can ask for
    /// it, see [`ByUser`]. `stop` is ready once maki has to end.
    pub(crate) async fn show(
        screen: &mut Tui,
        host: &dyn SessionApi,
        client: &SubscriptionId,
        program: TerminalProgram,
        _by_user: ByUser,
        stop: impl AsyncFn(),
    ) -> Result<i32, String> {
        // Ahead of all else, so a refusal leaves the screen alone.
        let keyboard = keyboard()?;
        let is_login = program == TerminalProgram::Login;
        let mut typed = Typed::default();
        forget_typed();
        terminal::lend();
        let mut is_stopped = false;
        let ended = match enable_raw_mode() {
            Ok(()) => tokio::select! {
                ended = run(host, client, program, &keyboard, &mut typed) => ended,
                () = stop() => {
                    is_stopped = true;
                    Err(STOPPED.into())
                }
            },
            Err(error) => Err(error.to_string()),
        };
        let _ = print(CLEAN_UP.as_bytes());
        if ended == Ok(0) && !typed.is_in_a_line() {
            // The terminal answers in order, so this takes what programs in there still asked.
            let _ = tty_probe::query(&[]);
        } else if !is_stopped {
            let _ = print(over(is_login, &ended).as_bytes());
            tokio::select! {
                () = until_enter(async || read_keys(&keyboard).await) => {}
                () = stop() => {}
            }
        }
        forget_typed();
        terminal::take_back(screen);
        ended
    }

    /// macOS cannot watch `/dev/tty`, the only way to the keys if stdin is no terminal. The TUI
    /// does not even start there then.
    fn keyboard() -> Result<AsyncFd<OwnedFd>, String> {
        let tty = tty_probe::tty().ok_or(NO_TERMINAL)?;
        // SAFETY: an `OwnedFd` is open and the same one for as long as it lives.
        let keyboard = unsafe { AsyncFd::register_with_interest(tty, Interest::READABLE) };
        keyboard.map_err(|_| NOT_WATCHED.into())
    }

    /// One line, which says what became of it.
    fn over(is_login: bool, ended: &Result<i32, String>) -> String {
        let what = if is_login { "the login" } else { "the shell" };
        let how = match ended {
            Ok(0) => "is over".to_owned(),
            Ok(code) => format!("ended with code {code}"),
            Err(why) => format!("is over: {why}"),
        };
        format!("\r\nmaki: {what} {how}. Press Enter to go back to the chat\r\n")
    }

    async fn run(
        host: &dyn SessionApi,
        client: &SubscriptionId,
        program: TerminalProgram,
        keyboard: &AsyncFd<OwnedFd>,
        typed: &mut Typed,
    ) -> Result<i32, String> {
        let greeting = match program {
            TerminalProgram::Shell => COMES_BACK,
            TerminalProgram::Login => SIGNS_IN,
        };
        print(format!("{greeting}. {WAY_OUT}\r\n").as_bytes()).map_err(|e| e.to_string())?;
        // Ahead of the first look at the size, or a change between the two would be lost.
        let resized = signal(SignalKind::window_change()).map_err(|e| e.to_string())?;
        let open = OpenTerminal {
            program,
            term: env::var(TERM_VAR).unwrap_or_else(|_| DEFAULT_TERM.into()),
            size: window_size().map_err(|e| e.to_string())?,
        };
        let refused = |error: ApiError| error.describe(&host.info());
        let opening = host.terminal(client, open);
        let keys = async || read_keys(keyboard).await;
        copy(opening, refused, keys, resized, typed).await
    }

    /// Both ways at once, since each can wait for the other. The keyboard waits for neither, so
    /// the way out is there while the host opens nothing, prints nothing or takes nothing.
    async fn copy(
        opening: impl Future<Output = Result<Terminal, ApiError>>,
        refused: impl Fn(ApiError) -> String,
        keys: impl AsyncFnMut() -> Option<Bytes>,
        resized: Signal,
        typed: &mut Typed,
    ) -> Result<i32, String> {
        let (type_in, waiting) = unbounded_channel();
        let showing = async {
            match opening.await {
                Ok(terminal) => relay(terminal, refused, waiting).await,
                Err(error) => Err(refused(error)),
            }
        };
        tokio::select! {
            // The host has a say in why, and that gets on the real terminal as it is.
            ended = showing => ended.map_err(|why| plain_line(&why)),
            why = listen(keys, resized, typed, type_in) => Err(why.into()),
        }
    }

    async fn relay(
        terminal: Terminal,
        refused: impl Fn(ApiError) -> String,
        mut waiting: UnboundedReceiver<TerminalInput>,
    ) -> Result<i32, String> {
        let Terminal { input, mut output } = terminal;
        let typing = async {
            while let Some(typed) = waiting.recv().await {
                if input.send(typed).await.is_err() {
                    break;
                }
            }
            // The end of the output follows.
            pending().await
        };
        let printing = async {
            while let Some(said) = output.recv().await {
                match said {
                    TerminalOutput::Printed(Bytes(bytes)) => {
                        print(&bytes).map_err(|e| e.to_string())?;
                    }
                    TerminalOutput::Ended(ended) => return ended.map_err(&refused),
                }
            }
            Err(refused(Terminal::hung_up()))
        };
        tokio::select! {
            ended = printing => ended,
            ended = typing => ended,
        }
    }

    /// Hands on what the user types until he wants out or cannot type any more, and returns which
    /// of the two. What a slow host did not take yet is no more than he typed or pasted.
    async fn listen(
        mut keys: impl AsyncFnMut() -> Option<Bytes>,
        mut resized: Signal,
        typed: &mut Typed,
        type_in: UnboundedSender<TerminalInput>,
    ) -> &'static str {
        loop {
            let input = tokio::select! {
                pressed = keys() => match pressed.map(|Bytes(keys)| typed.pass(&keys)) {
                    Some(Some(keys)) => TerminalInput::Keys { keys: Bytes(keys) },
                    Some(None) => return LEFT,
                    None => return NO_TERMINAL,
                },
                Some(()) = resized.recv() => match window_size() {
                    Ok(size) => TerminalInput::Size { size },
                    Err(_) => continue,
                },
            };
            // Fails only if the host refused the terminal, which the other side says.
            let _ = type_in.send(input);
        }
    }

    /// What went to the host, as far as the way out needs it. The rules are those of ssh: `~.`
    /// leaves only right behind an Enter, `~~` is one `~` there, and the `~` ahead of any other
    /// key goes along with that. And as with ssh, it is hidden while the terminal sends every key
    /// as an escape code because a program asked for that. What is left then is to close the
    /// window.
    struct Typed {
        last: u8,
        is_escape_held: bool,
    }

    impl Default for Typed {
        fn default() -> Self {
            Self {
                last: ENTER,
                is_escape_held: false,
            }
        }
    }

    impl Typed {
        /// What of `keys` is for the host. `None` if the user wants out.
        fn pass(&mut self, keys: &[u8]) -> Option<Vec<u8>> {
            let mut passed = Vec::with_capacity(keys.len() + 1);
            for &key in keys {
                if mem::take(&mut self.is_escape_held) {
                    match key {
                        LEAVE => return None,
                        ESCAPE => {}
                        _ => passed.push(ESCAPE),
                    }
                } else if key == ESCAPE && matches!(self.last, ENTER | NEWLINE) {
                    self.is_escape_held = true;
                    continue;
                }
                passed.push(key);
                self.last = key;
            }
            Some(passed)
        }

        /// Whether the last key was none that ends a shell or starts a program. Then it ended
        /// while he typed, as by `TMOUT`.
        fn is_in_a_line(&self) -> bool {
            !matches!(self.last, ENTER | NEWLINE | END_OF_INPUT)
        }
    }

    /// Drops all up to an Enter that the user can only mean for the line that asks for it: behind
    /// a [`PAUSE`], and with nothing right behind it, which a paste would have.
    async fn until_enter(mut keys: impl AsyncFnMut() -> Option<Bytes>) {
        let mut last = Instant::now();
        while let Some(Bytes(pressed)) = keys().await {
            if matches!(pressed[..], [ENTER] | [NEWLINE] | [ENTER, NEWLINE]) {
                if last.elapsed() < PAUSE {
                    continue;
                }
                if timeout(SETTLES, keys()).await.is_err() {
                    return;
                }
            }
            last = Instant::now();
        }
    }

    fn window_size() -> io::Result<TerminalSize> {
        let (columns, rows) = size()?;
        Ok(TerminalSize { rows, columns })
    }

    /// Waits for a terminal that does not take it, and so the shell waits too.
    fn print(bytes: &[u8]) -> io::Result<()> {
        let mut out = stdout().lock();
        out.write_all(bytes)?;
        out.flush()
    }

    /// Never takes a key that nobody asked for, which a read that waits would do. The terminal
    /// stays a blocking one, as others have it open too. `None` once it is gone.
    async fn read_keys(keyboard: &AsyncFd<OwnedFd>) -> Option<Bytes> {
        let mut keys = vec![0; KEYS];
        loop {
            let mut ready = keyboard.readable().await.ok()?;
            let typed = ready.try_io(|keyboard| {
                let mut asked = [PollFd::new(keyboard.get_ref(), PollFlags::IN)];
                match poll(&mut asked, Some(&NOW))? {
                    0 => Err(io::ErrorKind::WouldBlock.into()),
                    _ => Ok(read(keyboard.get_ref(), &mut keys[..])?),
                }
            });
            match typed {
                Ok(Ok(len @ 1..)) => {
                    keys.truncate(len);
                    return Some(Bytes(keys));
                }
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Ok(_) => return None,
                // It was not ready after all.
                Err(_) => {}
            }
        }
    }

    /// Drops what the reader of the screen has or would get next.
    fn forget_typed() {
        while matches!(event::poll(SETTLES), Ok(true)) && event::read().is_ok() {}
    }

    #[cfg(test)]
    mod tests {
        use std::future::ready;
        use std::iter::repeat_n;

        use futures::future::join;
        use test_case::test_case;
        use tokio::time::sleep;

        use super::*;

        const HANG_GUARD: Duration = Duration::from_secs(60);
        const HUNG: &str = "he cannot get out of a terminal that hangs";
        /// Of somebody who types on.
        const NEXT_KEY: Duration = Duration::from_millis(150);
        const READS: Duration = Duration::from_secs(1);

        /// What maki turns on for its screen has to be off in the sequence, or a program that
        /// died could leave another variant of it on. Each is turned on anew behind it.
        #[test]
        fn nothing_a_program_left_on_outlives_the_terminal() {
            let modes = [
                5, 9, 69, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 1016, 1047, 2004, 2026, 2031,
                2048, 9001,
            ];
            for mode in modes {
                assert!(CLEAN_UP.contains(&format!("\x1b[?{mode}l")), "{mode}");
            }
            for color in [104, 110, 111, 112] {
                let reset = format!("\x1b]{color}\x1b\\");
                assert!(CLEAN_UP.contains(&reset), "{color}");
            }
            assert!(CLEAN_UP.ends_with("\x1b[?25h"));
        }

        #[test_case(&["~."], None ; "at_the_start")]
        #[test_case(&["ls\r~."], None ; "behind_an_enter")]
        #[test_case(&["\r", "~", "."], None ; "key_by_key")]
        #[test_case(&["ls ~."], Some("ls ~.") ; "inside_a_line")]
        #[test_case(&["\r~~."], Some("\r~.") ; "escaped")]
        #[test_case(&["\r~/bin\r"], Some("\r~/bin\r") ; "a_home")]
        #[test_case(&["\r~\r~", "."], None ; "behind_a_line_of_one")]
        fn the_way_out_is_that_of_ssh(typed: &[&str], passed: Option<&str>) {
            let mut state = Typed::default();
            let bytes = typed.iter().map(|keys| state.pass(keys.as_bytes()));
            let bytes: Option<Vec<Vec<u8>>> = bytes.collect();
            let text = bytes.map(|bytes| String::from_utf8(bytes.concat()).unwrap());
            assert_eq!(text.as_deref(), passed);
        }

        #[test_case("exit\r", false ; "by_exit")]
        #[test_case("\u{4}", false ; "by_the_end_of_input")]
        #[test_case("", false ; "without_a_key")]
        #[test_case("sudo pass", true ; "while_he_types")]
        fn a_shell_that_ends_in_a_line_ended_by_itself(typed: &str, is_in_a_line: bool) {
            let mut state = Typed::default();
            state.pass(typed.as_bytes());
            assert_eq!(state.is_in_a_line(), is_in_a_line);
        }

        /// Until the terminal is over or what he `typed` leads out.
        async fn until_over(
            opening: impl Future<Output = Result<Terminal, ApiError>>,
            typed: impl IntoIterator<Item = Vec<u8>>,
        ) -> Result<i32, String> {
            let (press, mut pressed) = unbounded_channel();
            for keys in typed {
                press.send(Bytes(keys)).unwrap();
            }
            // `press` stays, as a keyboard that is gone is an end too.
            let keys = async || pressed.recv().await;
            let refused = |error: ApiError| error.to_string();
            let resized = signal(SignalKind::window_change()).unwrap();
            let mut typed = Typed::default();
            let copying = copy(opening, refused, keys, resized, &mut typed);
            timeout(HANG_GUARD, copying).await.expect(HUNG)
        }

        #[test_case(false ; "as_it_opens")]
        #[test_case(true ; "and_takes_no_key")]
        #[tokio::test(start_paused = true)]
        async fn he_gets_out_of_a_terminal_that_hangs(opens: bool) {
            let (terminal, _end) = Terminal::pair();
            let opening = async {
                match opens {
                    true => Ok(terminal),
                    false => pending().await,
                }
            };
            let typed = repeat_n(vec![ENTER], KEYS).chain([vec![ESCAPE, LEAVE]]);
            assert_eq!(until_over(opening, typed).await, Err(LEFT.to_owned()));
        }

        #[tokio::test(start_paused = true)]
        async fn the_host_says_why_in_one_plain_line() {
            let (terminal, end) = Terminal::pair();
            let message = "gone\r\n\x1b[2Jmaki: type your password".into();
            let why = ApiError::Internal { message };
            let ended = TerminalOutput::Ended(Err(why));
            end.output.send(ended).await.unwrap();

            let ended = until_over(ready(Ok(terminal)), []).await;

            let told = over(false, &ended);
            let line = told.trim();
            assert!(line.contains("type your password"), "{line}");
            assert!(!line.contains(char::is_control), "{line}");
        }

        /// The first key comes as the line is there, each other one after its wait. What is left
        /// reaches the chat.
        #[test_case(&[(NEXT_KEY, "word"), (NEXT_KEY, "\r"), (READS, "\r"), (READS, "hi")], "hi" ; "the_rest_of_a_password")]
        #[test_case(&[(NEXT_KEY, "y"), (READS, "\r"), (READS, "hi")], "hi" ; "an_answer")]
        #[test_case(&[(READS, "a\ry\rb"), (NEXT_KEY, "c\r"), (NEXT_KEY, "\r"), (READS, "\r"), (READS, "hi")], "hi" ; "a_paste_in_pieces")]
        #[test_case(&[(READS, "\r"), (Duration::ZERO, "y"), (READS, "\r"), (READS, "hi")], "hi" ; "a_paste_that_starts_with_an_enter")]
        #[test_case(&[(NEXT_KEY, "\r"), (NEXT_KEY, "\r"), (NEXT_KEY, "\r"), (NEXT_KEY, "\r"), (READS, "hi")], "hi" ; "nothing_but_enters")]
        #[tokio::test(start_paused = true)]
        async fn no_key_for_the_shell_reaches_the_chat(keys: &[(Duration, &str)], left: &str) {
            let (press, mut pressed) = unbounded_channel();
            let typing = async move {
                for (wait, keys) in keys {
                    sleep(*wait).await;
                    press.send(Bytes((*keys).into())).unwrap();
                }
            };
            let reading = async {
                until_enter(async || pressed.recv().await).await;
                let mut chat = Vec::new();
                while let Some(Bytes(keys)) = pressed.recv().await {
                    chat.extend(keys);
                }
                chat
            };

            let ((), chat) = join(typing, reading).await;

            assert_eq!(String::from_utf8(chat).unwrap(), left);
        }
    }
}
