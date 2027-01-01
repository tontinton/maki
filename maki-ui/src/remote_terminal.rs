//! A terminal of the host in place of the screen, as the user asked for by `/terminal` or
//! `/login`. What it prints reaches the real terminal as it is, and what is typed reaches it the
//! same way, Ctrl+C and Ctrl+Z too. Then the screen comes back, whatever was left on in there.

#[cfg(unix)]
pub(crate) use unix::show;

#[cfg(not(unix))]
use {
    crate::app::ByUser,
    crate::backend::Tui,
    maki_agent::CancelToken,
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
    _stop: &CancelToken,
) -> Result<i32, String> {
    Err("not on Windows".into())
}

#[cfg(unix)]
mod unix {
    use std::env;
    use std::future::pending;
    use std::io::{self, Write, stdout};
    use std::os::fd::OwnedFd;
    use std::time::Duration;

    use crossterm::event;
    use crossterm::terminal::{enable_raw_mode, size};
    use maki_agent::CancelToken;
    use maki_protocol::{
        ApiError, Bytes, OpenTerminal, SessionApi, SubscriptionId, Terminal, TerminalInput,
        TerminalOutput, TerminalProgram, TerminalSize,
    };
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::read;
    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;
    use tokio::signal::unix::{SignalKind, signal};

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
    const COMES_BACK: &str =
        "maki: a shell where the session runs. `exit` goes back to the chat\r\n";
    const LOGIN_FAILED: &str = "\r\nmaki: the login failed. Press Enter to go back to the chat\r\n";
    const NO_TERMINAL: &str = "there is no terminal to type in";
    const STOPPED: &str = "maki was told to stop";
    /// Turns off what a program leaves on that died, or whose link did. What maki itself needs is
    /// turned on behind this.
    const CLEAN_UP: &str = concat!(
        // The end of a string that was cut, and of a frame.
        "\x1b\\\x1b[?2026l",
        // The keyboard modes of both screens, and the other screen. Not by 1049, which would
        // move the cursor to where it was before the shell.
        "\x1b[<99u\x1b[?1047l\x1b[<99u\x1b[>4m",
        // Origin, margins, wrap, insert, and the modes of the cursor keys and the keypad.
        "\x1b[?6l\x1b7\x1b[r\x1b8\x1b[?7h\x1b[4l\x1b[?1l\x1b>",
        // The character set and the colors.
        "\x1b(B\x0f\x1b[0m",
        // Mouse, focus, paste.
        "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l",
        "\x1b[?1004l\x1b[?2004l",
        "\x1b[?25h",
    );

    /// Returns the exit code, or why there is none. Nobody but the user can ask for it, see
    /// [`ByUser`].
    pub(crate) async fn show(
        screen: &mut Tui,
        host: &dyn SessionApi,
        client: &SubscriptionId,
        program: TerminalProgram,
        _by_user: ByUser,
        stop: &CancelToken,
    ) -> Result<i32, String> {
        forget_typed();
        terminal::teardown();
        let ended = match enable_raw_mode() {
            Ok(()) => tokio::select! {
                ended = run(host, client, program) => ended,
                () = stop.cancelled() => Err(STOPPED.into()),
            },
            Err(error) => Err(error.to_string()),
        };
        let _ = print(CLEAN_UP.as_bytes());
        // The rest was for the shell, and would be keys of the chat.
        forget_typed();
        terminal::resume(screen);
        ended
    }

    async fn run(
        host: &dyn SessionApi,
        client: &SubscriptionId,
        program: TerminalProgram,
    ) -> Result<i32, String> {
        let keyboard = tty_probe::tty().ok_or(NO_TERMINAL)?;
        let keyboard = AsyncFd::with_interest(keyboard, Interest::READABLE);
        let keyboard = keyboard.map_err(|e| e.to_string())?;
        let is_login = program == TerminalProgram::Login;
        if !is_login {
            print(COMES_BACK.as_bytes()).map_err(|e| e.to_string())?;
        }
        let code = copy(host, client, program, &keyboard).await?;
        if is_login && code != 0 {
            // Why it failed is about to go with the screen.
            print(LOGIN_FAILED.as_bytes()).map_err(|e| e.to_string())?;
            read_keys(&keyboard).await;
        }
        Ok(code)
    }

    /// Both ways at once, since each can wait for the other.
    async fn copy(
        host: &dyn SessionApi,
        client: &SubscriptionId,
        program: TerminalProgram,
        keyboard: &AsyncFd<OwnedFd>,
    ) -> Result<i32, String> {
        // Ahead of the first look at the size, or a change between the two would be lost.
        let mut resized = signal(SignalKind::window_change()).map_err(|e| e.to_string())?;
        let open = OpenTerminal {
            program,
            term: env::var(TERM_VAR).unwrap_or_else(|_| DEFAULT_TERM.into()),
            size: window_size().map_err(|e| e.to_string())?,
        };
        let refused = |error: ApiError| error.describe(&host.info());
        let opened = host.terminal(client, open).await;
        let Terminal { input, mut output } = opened.map_err(refused)?;
        let typing = async {
            loop {
                let typed = tokio::select! {
                    keys = read_keys(keyboard) => match keys {
                        Some(keys) => TerminalInput::Keys { keys },
                        None => return,
                    },
                    Some(()) = resized.recv() => match window_size() {
                        Ok(size) => TerminalInput::Size { size },
                        Err(_) => continue,
                    },
                };
                if input.send(typed).await.is_err() {
                    // The end of the output follows.
                    return pending().await;
                }
            }
        };
        let printing = async {
            while let Some(said) = output.recv().await {
                match said {
                    TerminalOutput::Printed(Bytes(bytes)) => {
                        print(&bytes).map_err(|e| e.to_string())?;
                    }
                    TerminalOutput::Ended(ended) => return ended.map_err(refused),
                }
            }
            Err(refused(Terminal::hung_up()))
        };
        tokio::select! {
            ended = printing => ended,
            () = typing => Err(NO_TERMINAL.into()),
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
        use super::*;

        /// What maki turns on for its screen has to be off in the sequence, or a program that
        /// died could leave another variant of it on. Each is turned on anew behind it.
        #[test]
        fn nothing_a_program_left_on_outlives_the_terminal() {
            for mode in [1000, 1002, 1003, 1004, 1006, 1015, 1047, 2004, 2026] {
                assert!(CLEAN_UP.contains(&format!("\x1b[?{mode}l")), "{mode}");
            }
            assert!(CLEAN_UP.ends_with("\x1b[?25h"));
        }
    }
}
