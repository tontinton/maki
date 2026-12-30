//! What maki says on stdout and stderr outside of the TUI.
//!
//! Std's `println!` and `eprintln!` panic once their reader is gone, like behind `| head -1`,
//! and that can be halfway through a command that changes something. The macros here take
//! their place under the same names, one `use maki_storage::println;` per file. They never
//! end a command. [`written`] tells it at the end whether output was lost.
//!
//! The default action of SIGPIPE would be shorter, but it kills just as halfway, and it holds
//! for each socket and each pipe to a child too.

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Write};
use std::sync::OnceLock;

pub const UNWRITTEN: &str = "cannot write to stdout";

/// Why stdout failed first.
static FAILED: OnceLock<io::Error> = OnceLock::new();

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::output::out(::std::format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! println {
    () => {
        $crate::output::out(::std::format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::output::out(::std::format_args!("{}\n", ::std::format_args!($($arg)*)))
    };
}

#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::output::err(::std::format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! eprintln {
    () => {
        $crate::output::err(::std::format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::output::err(::std::format_args!("{}\n", ::std::format_args!($($arg)*)))
    };
}

/// Flushes, since an error at the exit of the process is lost.
pub fn out(text: Arguments<'_>) {
    let mut out = io::stdout().lock();
    if let Err(error) = out.write_fmt(text).and_then(|()| out.flush()) {
        let _ = FAILED.set(error);
    }
}

pub fn err(text: Arguments<'_>) {
    let _ = io::stderr().write_fmt(text);
}

/// Whether the reader of stdout is gone, so a command that only prints can stop.
pub fn is_unread() -> bool {
    FAILED
        .get()
        .is_some_and(|error| error.kind() == ErrorKind::BrokenPipe)
}

/// Fails if output was lost, like on a full disk. A reader that had enough is no failure,
/// as with ripgrep.
pub fn written() -> Result<(), &'static io::Error> {
    match FAILED.get() {
        Some(error) if !is_unread() => Err(error),
        _ => Ok(()),
    }
}
