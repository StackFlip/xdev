//! Version of iOS or iPadOS.

use std::fmt;

/// Version of the system on a device, such as 17.4.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OsVersion {
    major: u32,
    minor: u32,
    patch: u32,
}

impl OsVersion {
    /// Creates a version whose patch number is zero.
    #[must_use]
    pub const fn new(major: u32, minor: u32) -> Self {
        Self {
            major,
            minor,
            patch: 0,
        }
    }

    /// Reads `ProductVersion` as the device reports it.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().split('.').map(|part| part.parse().ok());
        let major = parts.next()??;
        let minor = parts.next().unwrap_or(Some(0))?;
        let patch = parts.next().unwrap_or(Some(0))?;
        parts.next().is_none().then_some(Self {
            major,
            minor,
            patch,
        })
    }

    /// Returns the major number.
    #[must_use]
    pub const fn major(self) -> u32 {
        self.major
    }

    /// Returns the minor number.
    #[must_use]
    pub const fn minor(self) -> u32 {
        self.minor
    }
}

impl fmt::Display for OsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)?;
        if self.patch > 0 {
            write!(f, ".{}", self.patch)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_and_reject_other_text() {
        let version = |text| OsVersion::parse(text).unwrap();
        assert!(version("17.10") > version("17.4.1"));
        assert_eq!(version("27"), OsVersion::new(27, 0));
        assert_eq!(version("27.2.1").to_string(), "27.2.1");
        for text in ["", "17.x", "1.2.3.4", "-1"] {
            assert_eq!(OsVersion::parse(text), None, "{text}");
        }
    }
}
