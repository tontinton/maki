//! The session host behind `maki_protocol::SessionApi`.

#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod asks;
pub mod clock;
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
    AttachRequest, Attached, AttachedStack, AttachingHost, DEFAULT_RETAINED_EVENTS,
    ENDED_LOG_BYTES, FEATURE_VERSION, HostParams, HostSettings, LocalHost, LocalInput, LocalPost,
    LocalSession, LocalWork, PluginUi, SessionFactory, SetupRequest, TrustAsk, TrustGate, UiEvents,
    UiHub, WRITER_DRAIN, host_info, stored_message_id, stored_title,
};
pub use lua::{LuaHost, PluginFeed};
pub use runtime::background_after_input;
pub use stack::StackFactory;
