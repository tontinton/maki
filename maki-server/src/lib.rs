//! The session host behind `maki_protocol::SessionApi`.

mod asks;
mod host;
mod lua;
pub mod persist;
pub mod projection;
mod runtime;
pub mod services;
mod stack;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use host::{
    HostParams, HostSettings, LocalHost, PluginUi, SessionFactory, SetupRequest, UiEvents, UiHub,
};
pub use lua::LuaHost;
pub use runtime::{AttachedRuntime, background_after_input};
pub use stack::StackFactory;
