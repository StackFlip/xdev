//! Thin CLI entry point for StackFlip `xdev`.
//!
//! Process-global reads (`std::env::args_os` and `std::env::current_dir`) are isolated here;
//! all parsing, validation, and detection live in `xdev-core` with explicit inputs.

#![forbid(unsafe_code)]

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use xdev_core::cli::{emit_error, execute, parse_command};
use xdev_core::model::{HostPlatform, OutputFormat};

#[expect(
    clippy::disallowed_methods,
    reason = "binary entry point boundary captures argv and initial working directory once"
)]
fn collect_process_inputs() -> (Vec<String>, PathBuf) {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    (args, cwd)
}

fn main() -> ExitCode {
    let (args, cwd) = collect_process_inputs();
    let wants_json = args.iter().any(|arg| arg == "--json");
    let output_format = if wants_json {
        OutputFormat::Json
    } else {
        OutputFormat::Human
    };

    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();

    let code = match parse_command(&args, &cwd) {
        Ok(command) => execute(&command, HostPlatform::current(), &mut stdout, &mut stderr),
        Err(err) => emit_error(&err, output_format, &mut stdout, &mut stderr),
    };

    ExitCode::from(code)
}
