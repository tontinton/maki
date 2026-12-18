//! The session host behind `maki_protocol::SessionApi`.

mod lua;
pub mod projection;
mod runtime;

pub use lua::LuaHost;
pub use runtime::{RuntimeEvents, RuntimeParams, SessionRuntime, background_after_input};
