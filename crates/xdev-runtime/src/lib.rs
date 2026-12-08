//! Runtime execution backend for StackFlip `xdev` (artifact fetching, toolchain discovery,
//! SwiftPM cross-compilation, USB reverse tunneling, Metro/NitroUI orchestration, and macOS passthrough).

#![forbid(unsafe_code)]

pub mod artifacts;
pub mod expo_build;
pub mod expo_targets;
pub mod passthrough;
pub mod toolchain;
