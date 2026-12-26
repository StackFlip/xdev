//! Known-bad `xtool` versions published in the signed manifest that `xtoolbox` caches.

use std::path::PathBuf;

use semver::{Version, VersionReq};

use crate::build_common::read_bounded_bytes;
use crate::toolchain::EnvSnapshot;

/// Same cap as `xtoolbox` applies to its signed manifest.
const MANIFEST_BYTES_MAX: u64 = 1024 * 1024;
const ADVISORIES_MAX: usize = 64;
/// Update command used when an advisory does not name one.
pub(crate) const DEFAULT_REMEDY: &str = "xtoolbox update xtool";

/// Published problem affecting a range of `xtool` versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XtoolAdvisory {
    known_bad: VersionReq,
    /// First version that fixes the problem, when one exists.
    pub min_known_good: Option<Version>,
    reason: String,
    /// Shell command that moves the user off the affected version.
    pub remedy: String,
}

#[derive(serde::Deserialize)]
struct CachedManifest {
    #[serde(default)]
    advisories: Vec<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct RawAdvisory {
    component: String,
    known_bad: String,
    min_known_good: Option<String>,
    reason: String,
    remedy: Option<String>,
}

impl XtoolAdvisory {
    fn parse(value: serde_json::Value) -> Option<Self> {
        let raw: RawAdvisory = serde_json::from_value(value).ok()?;
        let texts = [Some(&raw.reason), raw.remedy.as_ref()];
        let printable = texts
            .into_iter()
            .flatten()
            .all(|text| !text.trim().is_empty() && !text.chars().any(char::is_control));
        if raw.component != "xtool" || !printable {
            return None;
        }
        Some(Self {
            known_bad: VersionReq::parse(&raw.known_bad).ok()?,
            min_known_good: raw
                .min_known_good
                .and_then(|version| Version::parse(&version).ok()),
            reason: raw.reason,
            remedy: raw.remedy.unwrap_or_else(|| DEFAULT_REMEDY.to_owned()),
        })
    }

    /// Renders the one-line warning shown for the installed `version`.
    #[must_use]
    pub fn message(&self, version: &str) -> String {
        let fixed = self
            .min_known_good
            .as_ref()
            .map_or_else(String::new, |good| format!(" (fixed in {good})"));
        format!(
            "xtool {version} has a {}{fixed}; run `{}`",
            self.reason, self.remedy
        )
    }
}

/// Resolves the manifest cached by `xtoolbox`, using the directory precedence of `xtoolbox` itself.
fn cached_manifest_path(env: &EnvSnapshot) -> Option<PathBuf> {
    let cache = if let Some(explicit) = &env.xtoolbox_cache_dir {
        explicit.clone()
    } else if let Some(home) = &env.xtoolbox_home {
        home.join("cache")
    } else if let Some(xdg) = env.xdg_cache_home.as_ref().filter(|dir| dir.is_absolute()) {
        xdg.join("xtoolbox")
    } else {
        env.home.as_ref()?.join(".cache/xtoolbox")
    };
    Some(cache.join("manifest.json"))
}

/// Returns the first published advisory affecting the installed `xtool` `version`.
///
/// `xtoolbox` verifies the manifest signature before caching it, and advisories only add text to
/// warnings, so a missing or unusable manifest is treated as having no advisories.
#[must_use]
pub fn find_xtool_advisory(env: &EnvSnapshot, version: &str) -> Option<XtoolAdvisory> {
    let installed = Version::parse(version).ok()?;
    let bytes = read_bounded_bytes(&cached_manifest_path(env)?, MANIFEST_BYTES_MAX).ok()?;
    let manifest: CachedManifest = serde_json::from_slice(&bytes).ok()?;
    manifest
        .advisories
        .into_iter()
        .take(ADVISORIES_MAX)
        .filter_map(XtoolAdvisory::parse)
        .find(|advisory| advisory.known_bad.matches(&installed))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;

    fn write_manifest(dir: &Path, advisories: &serde_json::Value) {
        fs::create_dir_all(dir).unwrap();
        let manifest = serde_json::json!({ "schema": 1, "advisories": advisories });
        fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    }

    fn sign_in_advisory() -> serde_json::Value {
        serde_json::json!({
            "component": "xtool",
            "known_bad": "<1.26.0",
            "min_known_good": "1.26.0",
            "reason": "known Apple sign-in failure",
            "remedy": "xtoolbox update xtool"
        })
    }

    #[test]
    fn known_bad_version_names_the_problem_the_fix_and_the_command() {
        let dir = TempDir::new().unwrap();
        write_manifest(dir.path(), &serde_json::json!([sign_in_advisory()]));
        let env = EnvSnapshot {
            xtoolbox_cache_dir: Some(dir.path().to_path_buf()),
            ..EnvSnapshot::default()
        };
        let advisory = find_xtool_advisory(&env, "1.24.0").unwrap();
        assert_eq!(
            advisory.message("1.24.0"),
            "xtool 1.24.0 has a known Apple sign-in failure (fixed in 1.26.0); run `xtoolbox update xtool`"
        );
        assert_eq!(find_xtool_advisory(&env, "1.26.0"), None);
    }

    #[test]
    fn manifest_is_found_with_the_same_precedence_as_xtoolbox() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let advisories = serde_json::json!([sign_in_advisory()]);
        let mut env = EnvSnapshot {
            home: Some(root.join("home")),
            ..EnvSnapshot::default()
        };
        assert_eq!(find_xtool_advisory(&env, "1.24.0"), None);
        write_manifest(&root.join("home/.cache/xtoolbox"), &advisories);
        assert!(find_xtool_advisory(&env, "1.24.0").is_some());

        env.xdg_cache_home = Some(root.join("xdg"));
        assert_eq!(find_xtool_advisory(&env, "1.24.0"), None);
        write_manifest(&root.join("xdg/xtoolbox"), &advisories);
        assert!(find_xtool_advisory(&env, "1.24.0").is_some());

        env.xtoolbox_home = Some(root.join("toolbox"));
        assert_eq!(find_xtool_advisory(&env, "1.24.0"), None);
        write_manifest(&root.join("toolbox/cache"), &advisories);
        assert!(find_xtool_advisory(&env, "1.24.0").is_some());

        env.xtoolbox_cache_dir = Some(root.join("explicit"));
        assert_eq!(find_xtool_advisory(&env, "1.24.0"), None);
    }

    #[test]
    fn unusable_entries_and_files_are_ignored() {
        let dir = TempDir::new().unwrap();
        let env = EnvSnapshot {
            xtoolbox_cache_dir: Some(dir.path().to_path_buf()),
            ..EnvSnapshot::default()
        };
        let with = |field: &str, value: serde_json::Value| {
            let mut advisory = sign_in_advisory();
            advisory[field] = value;
            advisory
        };
        write_manifest(
            dir.path(),
            &serde_json::json!([
                "not an object",
                with("component", "swift".into()),
                with("known_bad", "nonsense".into()),
                with("reason", "terminal \u{1b}[2J escape".into()),
            ]),
        );
        assert_eq!(find_xtool_advisory(&env, "1.24.0"), None);
        write_manifest(
            dir.path(),
            &serde_json::json!([with("component", "future".into()), sign_in_advisory()]),
        );
        assert!(find_xtool_advisory(&env, "1.24.0").is_some());
        assert_eq!(find_xtool_advisory(&env, "not-semver"), None);

        fs::write(dir.path().join("manifest.json"), "{").unwrap();
        assert_eq!(find_xtool_advisory(&env, "1.24.0"), None);
        let oversized = format!("{{\"advisories\":[]}}{}", " ".repeat(1024 * 1024));
        fs::write(dir.path().join("manifest.json"), oversized).unwrap();
        assert_eq!(find_xtool_advisory(&env, "1.24.0"), None);
    }
}
