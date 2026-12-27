//! Entry point of `xdev-device`.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use xdev_device_cli::{Inputs, run};

#[expect(
    clippy::disallowed_methods,
    reason = "binary entry point captures the arguments and the usbmuxd address once"
)]
fn main() -> ExitCode {
    let inputs = Inputs {
        args: std::env::args_os().collect(),
        usbmuxd_socket_address: std::env::var("USBMUXD_SOCKET_ADDRESS").ok(),
    };
    ExitCode::from(run(&inputs, &mut std::io::stdout(), &mut std::io::stderr()))
}
