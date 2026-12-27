//! Structured errors with a stable code and, where one is known, the fix.

use std::fmt;

use idevice::IdeviceError;

/// Stable machine-readable classification of a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// An argument is missing, malformed, or conflicts with another.
    InvalidArgument,
    /// The action changes the device and was not confirmed.
    ConfirmationRequired,
    /// `usbmuxd` does not accept connections.
    UsbmuxdUnreachable,
    /// No device, or more than one, matches the selection.
    DeviceSelection,
    /// This computer is not paired with the device.
    NotPaired,
    /// The device is locked.
    DeviceLocked,
    /// Developer Mode is off.
    DeveloperModeOff,
    /// The developer services are not available until a developer image is mounted.
    DeveloperImageMissing,
    /// The device does not offer the service.
    ServiceUnavailable,
    /// The iOS version is too old for the feature.
    UnsupportedVersion,
    /// The device did not answer in time.
    Timeout,
    /// The connection to the device was lost.
    ConnectionLost,
    /// The device refused the request.
    Rejected,
    /// The device sent something this library does not understand.
    Protocol,
    /// Reading or writing a local file failed.
    LocalIo,
    /// The feature is not implemented.
    Unimplemented,
}

/// Failure of a device operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceError {
    code: ErrorCode,
    message: String,
    hint: Option<String>,
}

/// Result of a device operation.
pub type Result<T> = std::result::Result<T, DeviceError>;

impl DeviceError {
    /// Creates an error without a hint.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
        }
    }

    /// Adds what the user can do about the error.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Creates an error for a response that does not follow the protocol.
    #[must_use]
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Protocol, message)
    }

    /// Creates an error for an invalid argument.
    #[must_use]
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgument, message)
    }

    /// Creates an error for a local file at `path`.
    #[must_use]
    pub fn local_io(path: &std::path::Path, source: &std::io::Error) -> Self {
        Self::new(ErrorCode::LocalIo, format!("{}: {source}", path.display()))
    }

    /// Returns the stable code.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        self.code
    }

    /// Returns the message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the hint.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, "\nhint: {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DeviceError {}

impl From<IdeviceError> for DeviceError {
    fn from(err: IdeviceError) -> Self {
        let (code, hint) = classify(&err);
        let detail = match &err {
            IdeviceError::Socket(source) => {
                format!("the connection to the device failed: {source}")
            }
            IdeviceError::InternalError(text) => format!("device client error: {text}"),
            other => other.to_string(),
        };
        let error = Self::new(code, detail);
        match hint {
            Some(hint) => error.with_hint(hint),
            None => error,
        }
    }
}

const UNLOCK_HINT: &str = "unlock the device, then try again";
const PAIR_HINT: &str = "unlock the device and tap Trust, then try again";

fn classify(err: &IdeviceError) -> (ErrorCode, Option<&'static str>) {
    match err {
        IdeviceError::Timeout => (
            ErrorCode::Timeout,
            Some("unlock the device, check its connection, then try again"),
        ),
        IdeviceError::Socket(_) | IdeviceError::NoEstablishedConnection => (
            ErrorCode::ConnectionLost,
            Some("reconnect the device, then try again"),
        ),
        IdeviceError::InvalidHostID
        | IdeviceError::PairingDialogResponsePending
        | IdeviceError::UserDeniedPairing => (ErrorCode::NotPaired, Some(PAIR_HINT)),
        IdeviceError::DeviceLocked | IdeviceError::PasswordProtected => {
            (ErrorCode::DeviceLocked, Some(UNLOCK_HINT))
        }
        IdeviceError::DeveloperModeNotEnabled => (
            ErrorCode::DeveloperModeOff,
            Some("turn on Developer Mode in Settings > Privacy & Security on the device"),
        ),
        IdeviceError::ImageNotMounted => (
            ErrorCode::DeveloperImageMissing,
            Some("run `xdev-device image ensure` to prepare the device"),
        ),
        IdeviceError::ServiceNotFound => (ErrorCode::ServiceUnavailable, None),
        IdeviceError::DeviceNotFound => (ErrorCode::DeviceSelection, None),
        IdeviceError::UnknownErrorType(kind) => classify_lockdown(kind),
        IdeviceError::UnexpectedResponse(_)
        | IdeviceError::Plist(_)
        | IdeviceError::NotEnoughBytes(..) => (ErrorCode::Protocol, None),
        _ => (ErrorCode::Rejected, None),
    }
}

/// Classifies an error name of the lockdown service.
fn classify_lockdown(kind: &str) -> (ErrorCode, Option<&'static str>) {
    match kind.split(':').next().unwrap_or(kind).trim() {
        "InvalidService" => (ErrorCode::ServiceUnavailable, None),
        "PasswordProtected" | "DeviceLocked" => (ErrorCode::DeviceLocked, Some(UNLOCK_HINT)),
        "InvalidHostID" | "PairingDialogResponsePending" | "UserDeniedPairing" => {
            (ErrorCode::NotPaired, Some(PAIR_HINT))
        }
        _ => (ErrorCode::Rejected, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_failures_keep_their_cause_and_explain_the_fix() {
        let cases = [
            (IdeviceError::InvalidHostID, ErrorCode::NotPaired, true),
            (
                IdeviceError::ServiceNotFound,
                ErrorCode::ServiceUnavailable,
                false,
            ),
            (
                IdeviceError::UnknownErrorType("PasswordProtected".to_owned()),
                ErrorCode::DeviceLocked,
                true,
            ),
            (
                IdeviceError::UnknownErrorType("Unheard".to_owned()),
                ErrorCode::Rejected,
                false,
            ),
        ];
        for (source, code, has_hint) in cases {
            let err = DeviceError::from(source);
            assert_eq!(err.code(), code);
            assert_eq!(err.hint().is_some(), has_hint, "{err}");
        }
    }
}
