//! Core domain model, project detection, and CLI contract for StackFlip `xdev`.

#![forbid(unsafe_code)]

pub mod cli;
mod cli_run_ios;
mod cli_start;
pub mod detect;
pub mod error;
pub mod model;
