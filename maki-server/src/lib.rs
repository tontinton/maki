//! The session host behind `maki_protocol::SessionApi`.

mod asks;
mod host;
mod lua;
pub mod projection;
mod runtime;
pub mod services;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use host::{HostParams, HostSettings, LocalHost, SessionFactory, SetupRequest};
pub use lua::LuaHost;
pub use runtime::{
    AttachedRuntime, RuntimeEvents, RuntimeParams, SessionRuntime, background_after_input,
};
