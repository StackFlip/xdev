//! Core domain model, project detection, and CLI contract for StackFlip `xdev`.

#![forbid(unsafe_code)]

pub mod actool;
pub mod app_extension;
mod app_intent_values;
pub mod app_intents;
pub mod autolinking;
pub mod automation;
mod bundle_seal;
pub mod car;
pub mod cli;
mod cli_debug;
pub mod cli_ecosystem;
mod cli_release;
mod cli_run_ios;
mod cli_sim;
mod cli_start;
pub mod codesign;
pub mod debug;
pub mod detect;
pub mod ecosystem;
pub mod error;
pub mod fingerprint;
pub mod glob;
pub mod ibtool;
pub mod macho;
pub mod model;
mod ordered_deflate;
pub mod overlay;
pub mod pbxproj;
pub mod plist_util;
pub mod png_codec;
pub mod podspec;
pub mod release;
pub mod simctl;
pub mod spm_config;
pub mod storyboard;
mod storyboard_colors;
mod storyboard_labels;
mod storyboard_nib;
mod storyboard_views;
mod storyboard_xml;
pub mod swift_const_values;
pub mod vector_pool;
pub mod xcstrings;
