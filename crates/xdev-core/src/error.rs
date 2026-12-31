//! Structured error types for `xdev-core`.

use std::fmt;
use std::path::Path;

/// Stable machine-readable error classification emitted in `--json` responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// CLI flag, value, or argument combination is invalid.
    InvalidArgument,
    /// Project root does not exist or does not contain a recognized mobile project.
    ProjectNotFound,
    /// Project manifest (`package.json`) failed JSON parsing or structure checks.
    InvalidManifest,
    /// An iOS pod required by a native module has no provider in the build graph.
    UnresolvedNativeDependency,
    /// Project manifest exceeded the bounded read cap.
    ManifestTooLarge,
    /// Filesystem read failed.
    IoError,
    /// Signing stopped before installation to protect existing development certificates.
    SigningConfirmationRequired,
    /// The device could not find the app after the installer reported success.
    InstallUnverified,
    /// Valid command recognized by Stage 0 whose runtime backend lands in a later stage.
    StageUnimplemented,
}

/// Structured error returned by `xdev-core` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdevError {
    code: ErrorCode,
    message: String,
    hint: Option<String>,
}

impl XdevError {
    /// Constructs a new error with a stable code and human-readable message.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
        }
    }

    /// Attaches an actionable remediation hint to this error.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Returns the stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        self.code
    }

    /// Returns the primary human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the optional remediation hint.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// Constructs an I/O error anchored to a specific path.
    #[must_use]
    pub fn io(path: &Path, source: &std::io::Error) -> Self {
        Self::new(
            ErrorCode::IoError,
            format!("failed reading {}: {source}", path.display()),
        )
    }
}

impl fmt::Display for XdevError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, "\nhint: {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for XdevError {}
