//! Native access to the developer services of iPhones and iPads.
//!
//! The crate knows nothing about `xdev` projects or builds (ADR-0005). It talks only to devices
//! that the user paired with this computer.

#![forbid(unsafe_code)]

pub mod accessibility;
pub mod apps;
pub mod backup;
pub mod crash;
mod datagrams;
pub mod debugger;
pub mod diagnostics;
pub mod display;
mod dtx;
pub mod error;
#[cfg(test)]
mod fake;
pub mod files;
pub mod images;
pub mod location;
pub mod logs;
pub mod management;
pub mod network;
pub mod pairing;
pub mod profiling;
pub mod recovery;
pub mod session;
pub mod tunnels;
pub mod version;
pub mod web_inspector;
pub mod xctest;
