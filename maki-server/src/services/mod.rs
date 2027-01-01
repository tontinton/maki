//! Host work every frontend shares, in plain agent, config and storage terms.
//! A frontend only translates to and from its own wire.

pub(crate) mod btw;
pub mod commands;
pub mod first_login;
pub mod mcp;
pub mod models;
pub mod question;
pub(crate) mod quota;
pub(crate) mod rules;
pub mod trust;
