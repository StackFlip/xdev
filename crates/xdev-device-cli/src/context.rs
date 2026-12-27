//! What every command needs: the device selection and the output.

use std::cell::RefCell;
use std::io::Write;

use serde::Serialize;
use xdev_device::error::{DeviceError, ErrorCode, Result};
use xdev_device::session::{ConnectOptions, Session};

/// Whether output is meant for people or for programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Readable text.
    Text,
    /// One JSON value per line.
    Json,
}

/// Device selection and output of one invocation.
pub struct Context<'a> {
    options: ConnectOptions,
    format: Format,
    confirmed: bool,
    out: RefCell<&'a mut dyn Write>,
    err: RefCell<&'a mut dyn Write>,
}

impl<'a> Context<'a> {
    pub fn new(
        options: ConnectOptions,
        format: Format,
        confirmed: bool,
        out: &'a mut dyn Write,
        err: &'a mut dyn Write,
    ) -> Self {
        Self {
            options,
            format,
            confirmed,
            out: RefCell::new(out),
            err: RefCell::new(err),
        }
    }

    pub const fn options(&self) -> &ConnectOptions {
        &self.options
    }

    pub const fn format(&self) -> Format {
        self.format
    }

    /// Connects to the selected device.
    ///
    /// # Errors
    ///
    /// Returns an error if the selection is not exactly one reachable device.
    pub async fn session(&self) -> Result<Session> {
        Session::open(&self.options).await
    }

    /// Fails unless the user passed `--yes`. Call it before any action that is hard to undo.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::ConfirmationRequired`].
    pub fn confirm(&self, consequence: &str) -> Result<()> {
        if self.confirmed {
            return Ok(());
        }
        Err(
            DeviceError::new(ErrorCode::ConfirmationRequired, consequence)
                .with_hint("add `--yes` to go ahead"),
        )
    }

    /// Prints a result: `value` as one line of JSON, or the text that `text` returns.
    ///
    /// Streams call it once per event.
    ///
    /// # Errors
    ///
    /// Returns an error if the output cannot be written.
    pub fn emit(&self, value: &impl Serialize, text: impl FnOnce() -> String) -> Result<()> {
        let line = match self.format {
            Format::Json => serde_json::to_string(value).map_err(|err| {
                DeviceError::protocol(format!("could not encode the result: {err}"))
            })?,
            Format::Text => text(),
        };
        write_line(&mut **self.out.borrow_mut(), &line)
    }

    /// Prints progress or a warning for people. Never part of the result.
    ///
    /// # Errors
    ///
    /// Returns an error if the output cannot be written.
    pub fn note(&self, line: &str) -> Result<()> {
        write_line(&mut **self.err.borrow_mut(), line)
    }

    /// Writes raw bytes of the result, such as a file sent to standard output.
    ///
    /// # Errors
    ///
    /// Returns an error if the output cannot be written.
    pub fn write_raw(&self, bytes: &[u8]) -> Result<()> {
        let mut out = self.out.borrow_mut();
        out.write_all(bytes)
            .and_then(|()| out.flush())
            .map_err(|err| output_error(&err))
    }
}

fn write_line(out: &mut dyn Write, line: &str) -> Result<()> {
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|err| output_error(&err))
}

fn output_error(err: &std::io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::LocalIo,
        format!("could not write the output: {err}"),
    )
}

impl std::fmt::Debug for Context<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("options", &self.options)
            .field("format", &self.format)
            .field("confirmed", &self.confirmed)
            .finish_non_exhaustive()
    }
}
