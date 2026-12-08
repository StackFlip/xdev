//! Core domain model, project detection, and CLI contract for StackFlip `xdev`.

#![forbid(unsafe_code)]

pub mod autolinking;
pub mod cli;
mod cli_run_ios;
mod cli_start;
pub mod detect;
pub mod error;
pub mod glob;
pub mod model;
pub mod pbxproj;
pub mod podspec;
pub mod spm_config;
