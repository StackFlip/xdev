//! Keep the embedded device CLI's output and diagnostics consistent with xdev.

use std::io::Write;
use xdev_core::cli::{EXIT_ERROR, EXIT_OK};
use xdev_core::model::OutputFormat;
use xdev_runtime::toolchain::resolve_usbmuxd_socket;

use super::ProcessInputs;

pub(super) fn run(
    inputs: &ProcessInputs,
    format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let socket = resolve_usbmuxd_socket(&inputs.env);
    let Err(error) = xdev_device_cli::run_embedded(&inputs.args, socket, stdout, stderr) else {
        return EXIT_OK;
    };
    let message = error.message().replace("xdev-device ", "xdev device ");
    let hint = error
        .hint()
        .map(|s| s.replace("xdev-device ", "xdev device "));
    match format {
        OutputFormat::Json => {
            let mut value = serde_json::json!({"ok":false,"code":error.code(),"message":message});
            if let Some(hint) = hint
                && let Some(fields) = value.as_object_mut()
            {
                fields.insert("hint".into(), hint.into());
            }
            drop(writeln!(stdout, "{value}"));
        }
        OutputFormat::Human => {
            drop(writeln!(stderr, "error: {message}"));
            if let Some(hint) = hint {
                drop(writeln!(stderr, "hint: {hint}"));
            }
        }
    }
    EXIT_ERROR
}
