//! Binary-level goldens: the real `maki` binary against a scripted provider,
//! snapshotting what each headless mode puts on the wire and on disk. They
//! are the proof that moving `-p`, the SDK and ACP onto the session host
//! changes neither.

mod acp;
mod harness;
mod print;
mod scripted_provider;
mod sdk;
