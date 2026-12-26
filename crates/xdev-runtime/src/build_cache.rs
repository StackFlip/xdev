//! Fingerprinted `.app` reuse: lookup, recording before installation, and `xtool` update recovery.

use std::fs;
use std::io::Read as _;
use std::path::Path;

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{CachedBuildEntry, NativeBuildCache};
use xdev_core::model::{
    BuildConfiguration, BundlerPolicy, DeviceSelector, InstallPolicy, RunIosOptions,
};
use xdev_core::overlay::StagedFile;

use crate::build_common::{LinuxBuildTarget, can_reuse_native_build_cache};

const RECOVERY_FILE: &str = "xtool-recovery.json";
const RECOVERY_BYTES_MAX: u64 = 4096;

/// Verified build whose device install failed, and the `xtool` its fingerprint covers.
///
/// Updating `xtool` changes every fingerprint. This record lets the next run recognize the same
/// sources, so the update that fixes signing does not also discard the finished build.
#[derive(Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct InstallRecovery {
    fingerprint: String,
    xtool_version: String,
}

/// Fingerprint of the current inputs plus the verified build that can be reused for it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BuildLookup {
    pub(crate) fingerprint: String,
    pub(crate) hit: Option<CachedBuildEntry>,
}

/// Finds a reusable build for the current inputs.
///
/// `compute` returns the fingerprint for a given `xtool` version, and `matches` applies the
/// pipeline's own validity checks to a candidate.
///
/// # Errors
///
/// Returns [`XdevError`] when `compute` fails.
pub(crate) fn lookup_build(
    options: &RunIosOptions,
    cache: &NativeBuildCache,
    build_root: &Path,
    xtool_version: Option<&str>,
    compute: &dyn Fn(Option<&str>) -> Result<String, XdevError>,
    matches: &dyn Fn(&CachedBuildEntry) -> bool,
) -> Result<BuildLookup, XdevError> {
    let fingerprint = compute(xtool_version)?;
    if !can_reuse_native_build_cache(options) {
        return Ok(BuildLookup {
            fingerprint,
            hit: None,
        });
    }
    let find = |key: &str| cache.lookup_valid(key).filter(|hit| matches(hit)).cloned();
    if let Some(hit) = find(&fingerprint) {
        return Ok(BuildLookup {
            fingerprint,
            hit: Some(hit),
        });
    }
    if let Some(recovery) = load_recovery(build_root)
        && Some(recovery.xtool_version.as_str()) != xtool_version
        && let Some(hit) = find(&recovery.fingerprint)
        && compute(Some(&recovery.xtool_version))? == recovery.fingerprint
    {
        return Ok(BuildLookup {
            fingerprint: recovery.fingerprint,
            hit: Some(hit),
        });
    }
    Ok(BuildLookup {
        fingerprint,
        hit: None,
    })
}

/// Destination for one verified build in the project's cache index.
pub(crate) struct BuildCacheSlot<'a> {
    pub(crate) cache: &'a mut NativeBuildCache,
    pub(crate) cache_path: &'a Path,
    pub(crate) fingerprint: &'a str,
}

impl BuildCacheSlot<'_> {
    /// Persists a verified bundle. Call this before installing, so that a failed install keeps it.
    ///
    /// Device bundles are stored unsigned: `xtool` signs a staged copy on every install.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when the index cannot be written.
    pub(crate) fn record(
        self,
        app_name: &str,
        bundle_identifier: &str,
        app_bundle_path: &Path,
        target: LinuxBuildTarget,
    ) -> Result<(), XdevError> {
        self.cache.entries.insert(
            self.fingerprint.to_owned(),
            CachedBuildEntry {
                fingerprint: self.fingerprint.to_owned(),
                app_name: app_name.to_owned(),
                bundle_identifier: bundle_identifier.to_owned(),
                app_bundle_path: app_bundle_path.to_path_buf(),
                signed: target.is_simulator(),
            },
        );
        self.cache.save_atomic(self.cache_path)
    }
}

/// Returns whether a plain re-run of `xdev run:ios -d` reuses the build made with `options`.
pub(crate) fn rerun_reuses_build(options: &RunIosOptions) -> bool {
    options.configuration == BuildConfiguration::Debug && options.bundler == BundlerPolicy::Start
}

/// Returns whether `options` ask for an install on a device or simulator.
pub(crate) fn wants_install(options: &RunIosOptions) -> bool {
    options.install == InstallPolicy::Install && options.device != DeviceSelector::GenericBuildOnly
}

/// Remembers a verified build whose install failed, for reuse after an `xtool` update.
///
/// # Errors
///
/// Returns [`XdevError`] when the record cannot be written.
pub(crate) fn record_failed_install(
    build_root: &Path,
    fingerprint: &str,
    xtool_version: &str,
) -> Result<(), XdevError> {
    let record = InstallRecovery {
        fingerprint: fingerprint.to_owned(),
        xtool_version: xtool_version.to_owned(),
    };
    let json = serde_json::to_vec(&record).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed serializing install recovery record: {err}"),
        )
    })?;
    StagedFile::write(&build_root.join(RECOVERY_FILE), &json)
}

/// Returns `None` for a missing or unreadable record: it only saves a rebuild.
fn load_recovery(build_root: &Path) -> Option<InstallRecovery> {
    let file = fs::File::open(build_root.join(RECOVERY_FILE)).ok()?;
    let mut bytes = Vec::new();
    file.take(RECOVERY_BYTES_MAX).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use xdev_core::cli::{Command, parse_command};

    use super::*;

    #[test]
    fn only_builds_a_plain_rerun_can_reuse_promise_to_skip_the_build() {
        for (flags, reused) in [
            (vec!["run:ios", "-d", "USB-1"], true),
            (vec!["run:ios", "--no-build-cache"], true),
            (vec!["run:ios", "--configuration", "Release"], false),
            (vec!["run:ios", "--no-bundler"], false),
        ] {
            let args: Vec<String> = flags.iter().map(|flag| (*flag).to_owned()).collect();
            let Command::RunIos(options) = parse_command(&args, Path::new("/app")).unwrap() else {
                panic!("expected run:ios options");
            };
            assert_eq!(rerun_reuses_build(&options), reused, "{flags:?}");
        }
    }
}
