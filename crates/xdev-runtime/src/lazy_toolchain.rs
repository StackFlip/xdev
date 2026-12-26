//! Toolchain probe that runs on first use and is then reused.

use std::cell::OnceCell;

use xdev_core::model::HostPlatform;

use crate::toolchain::{EnvSnapshot, ToolchainProbe, probe_toolchain};

/// Host toolchain that is probed when a caller first needs it.
///
/// The probe starts `swift`, `xtool`, and `xtoolbox`, which takes much longer than the requests
/// that never look at a toolchain.
#[derive(Debug)]
pub struct LazyToolchain {
    host: HostPlatform,
    env: EnvSnapshot,
    probe: OnceCell<ToolchainProbe>,
}

impl LazyToolchain {
    /// Remembers what to probe without starting any program.
    #[must_use]
    pub const fn new(host: HostPlatform, env: EnvSnapshot) -> Self {
        Self {
            host,
            env,
            probe: OnceCell::new(),
        }
    }

    /// Host Platform, known without probing.
    #[must_use]
    pub const fn host(&self) -> HostPlatform {
        self.host
    }

    /// Probes the toolchain on the first call and returns that result from then on.
    pub fn probe(&self) -> &ToolchainProbe {
        self.probe
            .get_or_init(|| probe_toolchain(self.host, &self.env))
    }
}
