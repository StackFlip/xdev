//! Apple sign-in check that runs before a USB device build instead of after it.

use std::fs;
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::RunIosOptions;
use xdev_core::overlay::StagedFile;

use crate::artifacts::hex_lower;
use crate::build_cache::wants_install;
use crate::build_common::{
    LinuxBuildTarget, SimInstallTarget, emit_build_phase, resolve_build_root, resolve_cache_base,
    resolve_linux_build_target,
};
use crate::toolchain::{EnvSnapshot, ToolchainProbe};
use crate::xtool_advisory::find_xtool_advisory;
use crate::xtool_install::{
    CapturedRun, XtoolFailure, XtoolFailureClass, classify_xtool_install_failure, run_captured,
};

const STAMP_FILE: &str = "xtool-preflight.json";
const STAMP_BYTES_MAX: u64 = 4096;
const STAMP_TTL: Duration = Duration::from_mins(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const SKIP_HINT: &str = "to build anyway, pass `--skip-preflight`";

/// Result of a preflight that found no reason to stop the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightOutcome {
    /// Not a USB install, or turned off with `--skip-preflight`.
    Skipped,
    /// The same `xtool` and account passed within the last ten minutes.
    Cached,
    /// The session is active and Anisette data was issued.
    Passed,
    /// A probe timed out or failed without a known cause; a warning was printed.
    Inconclusive,
}

/// Resolves the build target and, for USB installs, checks Apple sign-in before any build step.
///
/// # Errors
///
/// Returns [`XdevError`] when no target resolves or [`run_xtool_usb_preflight`] stops the build.
pub(crate) fn resolve_checked_build_target(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(LinuxBuildTarget, Option<SimInstallTarget>), XdevError> {
    let resolved = resolve_linux_build_target(options, wants_install(options), env)?;
    run_xtool_usb_preflight(options, resolved.0, probe, env, &mut std::io::stderr())?;
    Ok(resolved)
}

/// Checks the `xtool` session and Anisette data needed to sign for a USB device.
///
/// Warnings go to `stderr`. Probes that time out or fail for an unknown reason never stop a build.
///
/// # Errors
///
/// Returns [`XdevError`] with the fix when signing is known to fail.
pub fn run_xtool_usb_preflight(
    options: &RunIosOptions,
    target: LinuxBuildTarget,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<PreflightOutcome, XdevError> {
    if target.is_simulator() || !wants_install(options) || options.skip_preflight {
        return Ok(PreflightOutcome::Skipped);
    }
    // The pipelines report a missing xtool themselves.
    let Some(xtool_bin) = probe.xtool_bin.as_deref() else {
        return Ok(PreflightOutcome::Skipped);
    };
    let stamp_dir =
        resolve_cache_base(env).unwrap_or_else(|| resolve_build_root(&options.project_dir, env));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    emit_build_phase(options.output_format, "Checking Apple sign-in via xtool...");
    Preflight {
        xtool_bin,
        xtool_version: probe.xtool_version.as_deref(),
        env,
        stamp_path: stamp_dir.join(STAMP_FILE),
        timeout: PROBE_TIMEOUT,
    }
    .run(now, stderr)
}

/// Last successful check. The key is a digest, so no account detail is stored.
#[derive(serde::Deserialize, serde::Serialize)]
struct PreflightStamp {
    key: String,
    checked_at: u64,
}

struct Preflight<'a> {
    xtool_bin: &'a Path,
    xtool_version: Option<&'a str>,
    env: &'a EnvSnapshot,
    stamp_path: PathBuf,
    timeout: Duration,
}

impl Preflight<'_> {
    fn run(&self, now: Duration, stderr: &mut dyn Write) -> Result<PreflightOutcome, XdevError> {
        self.warn_about_advisory(stderr);
        let auth = match self.probe(&["auth", "status"]) {
            Ok(run) => run,
            Err(problem) => return self.resolve_problem(&problem, stderr),
        };
        let key = self.stamp_key(&auth.stdout);
        if self.has_fresh_stamp(&key, now) {
            return Ok(PreflightOutcome::Cached);
        }
        // App Store Connect API keys sign requests themselves and never use Anisette data.
        if !uses_api_key(&auth.stdout)
            && let Err(problem) = self.probe(&["ds", "anisette"])
        {
            return self.resolve_problem(&problem, stderr);
        }
        self.write_stamp(key, now);
        Ok(PreflightOutcome::Passed)
    }

    /// Runs one probe. Its stdout may hold Anisette secrets, so failures describe stderr only.
    fn probe(&self, args: &[&str]) -> Result<CapturedRun, XtoolFailure> {
        let mut cmd = Command::new(self.xtool_bin);
        cmd.args(args);
        if !self.env.path.is_empty() {
            cmd.env("PATH", &self.env.path);
        }
        let command = args.join(" ");
        let inconclusive = |summary: String| XtoolFailure {
            class: XtoolFailureClass::Unknown,
            summary,
        };
        let run = run_captured(&mut cmd, self.timeout, &mut |_| {})
            .map_err(|err| inconclusive(format!("`xtool {command}` did not start: {err}")))?;
        let Some(status) = run.status else {
            let limit = self.timeout.as_secs();
            return Err(inconclusive(format!(
                "`xtool {command}` gave no answer within {limit}s"
            )));
        };
        if is_logged_out(args, &run.stdout) {
            return Err(XtoolFailure {
                class: XtoolFailureClass::AuthSessionInvalid,
                summary: "not logged in to an Apple account".to_owned(),
            });
        }
        if status.success() {
            return Ok(run);
        }
        Err(classify_xtool_install_failure(
            &run.stderr,
            &[],
            status.code(),
        ))
    }

    /// Stops the build only for failures that signing is certain to hit again.
    fn resolve_problem(
        &self,
        problem: &XtoolFailure,
        stderr: &mut dyn Write,
    ) -> Result<PreflightOutcome, XdevError> {
        if !matches!(
            problem.class,
            XtoolFailureClass::AnisetteOrAuthServiceChanged | XtoolFailureClass::AuthSessionInvalid
        ) {
            drop(writeln!(
                stderr,
                "warning: could not check Apple sign-in ({}); continuing with the build",
                problem.summary
            ));
            return Ok(PreflightOutcome::Inconclusive);
        }
        let advisory = self
            .xtool_version
            .and_then(|version| find_xtool_advisory(self.env, version));
        let remedy = problem.class.remedy(advisory.as_ref()).unwrap_or_default();
        Err(XdevError::new(
            ErrorCode::IoError,
            format!("Apple sign-in check failed: {}", problem.summary),
        )
        .with_hint(format!("{remedy}\n{SKIP_HINT}")))
    }

    fn warn_about_advisory(&self, stderr: &mut dyn Write) {
        if let Some(version) = self.xtool_version
            && let Some(advisory) = find_xtool_advisory(self.env, version)
        {
            drop(writeln!(stderr, "warning: {}", advisory.message(version)));
        }
    }

    fn stamp_key(&self, auth_status: &[u8]) -> String {
        let mut hasher = Sha256::new();
        for part in [
            self.xtool_bin.as_os_str().as_encoded_bytes(),
            self.xtool_version.unwrap_or_default().as_bytes(),
            auth_status,
        ] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        hex_lower(&hasher.finalize())
    }

    fn has_fresh_stamp(&self, key: &str, now: Duration) -> bool {
        let Ok(file) = fs::File::open(&self.stamp_path) else {
            return false;
        };
        let mut bytes = Vec::new();
        if file.take(STAMP_BYTES_MAX).read_to_end(&mut bytes).is_err() {
            return false;
        }
        serde_json::from_slice::<PreflightStamp>(&bytes).is_ok_and(|stamp| {
            stamp.key == key
                && now
                    .checked_sub(Duration::from_secs(stamp.checked_at))
                    .is_some_and(|age| age < STAMP_TTL)
        })
    }

    /// A stamp that cannot be written only means the next run checks again.
    fn write_stamp(&self, key: String, now: Duration) {
        let stamp = PreflightStamp {
            key,
            checked_at: now.as_secs(),
        };
        if let Some(dir) = self.stamp_path.parent()
            && fs::create_dir_all(dir).is_ok()
            && let Ok(json) = serde_json::to_vec(&stamp)
        {
            drop(StagedFile::write(&self.stamp_path, &json));
        }
    }
}

/// `xtool auth status` reports a missing session on stdout and still exits successfully.
fn is_logged_out(args: &[&str], stdout: &[u8]) -> bool {
    args == ["auth", "status"]
        && String::from_utf8_lossy(stdout)
            .to_ascii_lowercase()
            .contains("logged out")
}

fn uses_api_key(auth_status: &[u8]) -> bool {
    String::from_utf8_lossy(auth_status)
        .lines()
        .any(|line| line.trim_start_matches("- ").starts_with("Issuer ID:"))
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    const LOGGED_IN: &str = "echo 'Logged in.'; echo '- Apple ID: dev@example.com'";
    const NOW: Duration = Duration::from_hours(500_000);

    struct Fixture {
        dir: TempDir,
        env: EnvSnapshot,
    }

    impl Fixture {
        fn new(auth: &str, anisette: &str) -> Self {
            let dir = TempDir::new().unwrap();
            let env = EnvSnapshot {
                xtoolbox_cache_dir: Some(dir.path().join("toolbox")),
                ..EnvSnapshot::default()
            };
            let fixture = Self { dir, env };
            fixture.install(auth, anisette);
            fixture
        }

        fn install(&self, auth: &str, anisette: &str) {
            let log = self.dir.path().join("calls.log");
            let xtool = self.dir.path().join("xtool");
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in\n'auth status') {auth} ;;\n'ds anisette') {anisette} ;;\nesac\n",
                log.display()
            );
            fs::write(&xtool, script).unwrap();
            crate::test_support::make_executable(&xtool).unwrap();
        }

        fn run(
            &self,
            version: &str,
            now: Duration,
        ) -> (Result<PreflightOutcome, XdevError>, String) {
            self.run_within(version, now, Duration::from_secs(10))
        }

        fn run_within(
            &self,
            version: &str,
            now: Duration,
            timeout: Duration,
        ) -> (Result<PreflightOutcome, XdevError>, String) {
            let mut stderr = Vec::new();
            let outcome = Preflight {
                xtool_bin: &self.dir.path().join("xtool"),
                xtool_version: Some(version),
                env: &self.env,
                stamp_path: self.dir.path().join("cache").join(STAMP_FILE),
                timeout,
            }
            .run(now, &mut stderr);
            (outcome, String::from_utf8(stderr).unwrap())
        }

        fn calls(&self) -> String {
            fs::read_to_string(self.dir.path().join("calls.log")).unwrap()
        }

        fn stamp(&self) -> Option<String> {
            fs::read_to_string(self.dir.path().join("cache").join(STAMP_FILE)).ok()
        }
    }

    #[test]
    fn success_is_reused_for_ten_minutes_per_version_and_account() {
        let fx = Fixture::new(LOGGED_IN, "echo 'X-Apple-I-MD: secret'");
        let outcome = |version: &str, now| fx.run(version, now).0.unwrap();
        assert_eq!(outcome("1.26.0", NOW), PreflightOutcome::Passed);
        let stamp = fx.stamp().unwrap();
        assert!(!stamp.contains("example.com") && !stamp.contains("secret"));

        let soon = NOW + Duration::from_secs(599);
        assert_eq!(outcome("1.26.0", soon), PreflightOutcome::Cached);
        assert_eq!(fx.calls().matches("ds anisette").count(), 1);

        assert_eq!(
            outcome("1.26.0", NOW + Duration::from_mins(10)),
            PreflightOutcome::Passed
        );
        assert_eq!(outcome("1.26.0", NOW), PreflightOutcome::Passed);
        assert_eq!(outcome("1.27.0", NOW), PreflightOutcome::Passed);
        fx.install("echo 'Logged in.'; echo '- Apple ID: b@example.com'", ":");
        assert_eq!(outcome("1.27.0", NOW), PreflightOutcome::Passed);
    }

    #[test]
    fn known_sign_in_failures_stop_with_the_exact_command() {
        let cases = [
            ("echo 'Logged out'", ":", "`xtoolbox xtool auth login`"),
            (
                LOGGED_IN,
                "echo 'Error: session has expired' >&2; exit 1",
                "`xtoolbox xtool auth login`",
            ),
            (
                LOGGED_IN,
                "echo 'secret-otp'; echo 'missing X-Apple-I-MD-RINFO' >&2; exit 1",
                "`xtoolbox update xtool`",
            ),
        ];
        for (auth, anisette, fix) in cases {
            let fx = Fixture::new(auth, anisette);
            let err = fx.run("1.26.0", NOW).0.unwrap_err();
            let text = err.to_string();
            assert!(text.contains(fix), "{text}");
            assert!(text.contains("--skip-preflight"), "{text}");
            assert!(!text.contains("secret-otp"), "{text}");
            assert_eq!(fx.stamp(), None);
        }
    }

    #[test]
    fn unclear_probe_failures_warn_without_stopping_or_caching() {
        for anisette in ["echo 'Error: odd problem' >&2; exit 1", "exec sleep 5"] {
            let fx = Fixture::new(LOGGED_IN, anisette);
            let (outcome, stderr) = fx.run_within("1.26.0", NOW, Duration::from_secs(1));
            assert_eq!(outcome.unwrap(), PreflightOutcome::Inconclusive);
            assert!(stderr.contains("continuing with the build"), "{stderr}");
            assert_eq!(fx.stamp(), None);
        }
    }

    #[test]
    fn anisette_server_busy_warns_without_stopping_or_caching() {
        let busy = r#"printf '%s\n' 'POST https://ani.sidestore.io/v3/get_headers failed: HTTP 503. Details:' '{"message":"server busy","result":"Busy"}' >&2; exit 1"#;
        let fx = Fixture::new(LOGGED_IN, busy);
        let (outcome, stderr) = fx.run("1.26.0", NOW);
        assert_eq!(outcome.unwrap(), PreflightOutcome::Inconclusive);
        assert!(stderr.contains("continuing with the build"), "{stderr}");
        assert!(!stderr.contains("xtoolbox update xtool"), "{stderr}");
        assert_eq!(fx.stamp(), None);
    }

    #[test]
    fn api_key_sessions_need_no_anisette_data() {
        let auth = "echo 'Logged in.'; echo '- ASC key ID: K'; echo '- Issuer ID: I'";
        let fx = Fixture::new(auth, "exit 1");
        assert_eq!(fx.run("1.26.0", NOW).0.unwrap(), PreflightOutcome::Passed);
        assert_eq!(fx.calls(), "auth status\n");
    }

    #[test]
    fn known_bad_version_is_announced_before_the_build() {
        let fx = Fixture::new(LOGGED_IN, ":");
        let cache = fx.dir.path().join("toolbox");
        fs::create_dir_all(&cache).unwrap();
        fs::write(
            cache.join("manifest.json"),
            r#"{"advisories":[{"component":"xtool","known_bad":"<1.26.0","min_known_good":"1.26.0","reason":"known Apple sign-in failure","remedy":"xtoolbox update xtool"}]}"#,
        )
        .unwrap();
        let (_, stderr) = fx.run("1.24.0", NOW);
        assert_eq!(
            stderr,
            "warning: xtool 1.24.0 has a known Apple sign-in failure (fixed in 1.26.0); run `xtoolbox update xtool`\n"
        );
        assert_eq!(fx.run("1.26.0", NOW).1, "");
    }
}
