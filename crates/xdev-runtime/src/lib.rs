//! Runtime execution backend for StackFlip `xdev` (artifact fetching, toolchain discovery,
//! SwiftPM cross-compilation, USB reverse tunneling, Metro/NitroUI orchestration, and macOS passthrough).

#![forbid(unsafe_code)]

mod app_intents;
pub mod artifacts;
pub mod automation;
pub mod bare_rn;
mod build_cache;
pub mod build_common;
pub mod cache;
pub mod codegen_cache;
pub mod darwin_tools;
pub mod debug;
pub mod debug_symbols;
pub mod dev_client;
mod device_images;
pub mod device_picker;
mod dvt_launch;
mod early_metro;
pub mod ecosystem;
pub mod expo_build;
pub mod expo_dev_launcher_autoconnect;
mod expo_extension_plist;
pub mod expo_extensions;
mod expo_release;
pub mod expo_resources;
pub mod expo_shim;
pub mod expo_targets;
mod expo_widgets_bundle;
pub mod hermes;
mod install_stall;
pub mod lazy_toolchain;
pub mod macos_sim;
pub mod metro;
mod metro_startup;
#[cfg(test)]
mod mock_usbmuxd;
mod momc;
mod native_cache;
pub mod nitro_shim;
pub mod nitro_ui;
pub mod passthrough;
pub mod plan;
pub mod plugin_proxy;
pub mod pod_quirks;
pub mod release;
pub mod rn_spm;
pub mod simctl;
mod swift_scan;
pub mod swift_sdk_compat;
mod swift_stamp;
#[cfg(all(test, unix))]
mod test_support;
pub mod toolchain;
pub mod usb_launch;
pub mod usbmux;
pub mod xtool_advisory;
pub mod xtool_install;
pub mod xtool_preflight;
