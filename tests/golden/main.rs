//! Binary-level goldens: the real `maki` binary against a scripted provider,
//! snapshotting what each headless mode puts on the wire and on disk. They
//! are the proof that moving `-p`, the SDK and ACP onto the session host
//! changes neither.

// Only the Linux `remote` module uses some of the shared helpers.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod acp;
mod harness;
#[cfg(target_os = "linux")]
mod hosts;
mod print;
#[cfg(target_os = "linux")]
mod remote;
#[cfg(target_os = "linux")]
mod remote_tui;
mod resume;
mod scripted_provider;
mod sdk;
#[cfg(unix)]
mod stop;
mod unread;
