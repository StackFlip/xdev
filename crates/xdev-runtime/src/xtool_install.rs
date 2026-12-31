//! `xtool install` runner: captures output, classifies failures, and retries only transient ones.

use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use xdev_core::debug::{REDACTED_PLACEHOLDER, redact_sensitive_text};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{DeviceSelector, RunIosOptions};
use xdev_core::overlay::{SafeOutputRoot, StagedFile, retry_interrupted};

use crate::build_cache::{record_failed_install, rerun_reuses_build};
use crate::build_common::{
    read_prebuilt_bundle_metadata, resolve_cache_base, resolve_install_artifact_path,
    resolve_xtool_bundle_identifier,
};
use crate::dvt_launch::{DvtTarget, restart_running_app_over_dvt};
use crate::install_stall::{AppRestarter, InstallStall};
use crate::toolchain::{EnvSnapshot, remedy, resolve_usbmuxd_socket};
use crate::usb_launch::resolve_usb_launch_udid;
use crate::xtool_advisory::{DEFAULT_REMEDY, XtoolAdvisory, find_xtool_advisory};

const SUMMARY_CHARS_MAX: usize = 200;
/// Trailing bytes kept per output stream; `xtool` traces are far smaller.
const CAPTURE_BYTES_MAX: usize = 1024 * 1024;
/// Longest progress line that is looked at while `xtool` runs.
const STATUS_BYTES_MAX: usize = 256;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Time allowed for output readers after exit, in case a helper process keeps the pipe open.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const INSTALL_TIMEOUT: Duration = Duration::from_mins(30);
const INSTALL_HEARTBEAT: Duration = Duration::from_secs(60);
/// Time the device may spend on one step of an installation before an open app is suspected.
const INSTALL_STALL: Duration = Duration::from_secs(10);
const RESTART_TIMEOUT: Duration = Duration::from_secs(15);
const INSTALL_LOG_FILE: &str = "xtool-install.log";
const TRANSIENT_INSTALL_ATTEMPTS_MAX: u32 = 2;
const ANISETTE_BUSY_INSTALL_ATTEMPTS_MAX: u32 = 3;
const DEFAULT_ANISETTE_RETRY_BACKOFF: Duration = Duration::from_secs(2);

/// Actionable cause of a failed `xtool` signing, provisioning, or USB install step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum XtoolFailureClass {
    /// Apple's sign-in service or its Anisette requirements no longer match this `xtool`.
    AnisetteOrAuthServiceChanged,
    /// The remote Anisette sign-in data server is temporarily busy or unreachable.
    AnisetteServerBusy,
    /// No usable Apple session: logged out, expired, or waiting for two-factor authentication.
    AuthSessionInvalid,
    /// The device does not trust the developer certificate yet.
    UntrustedCertificate,
    /// Signing stopped because xtool required confirmation to revoke certificates.
    CertificateRevocationRequired,
    /// The device is locked or has not trusted this computer.
    DeviceLocked,
    /// An Apple account limit on App IDs, devices, or installed apps was reached.
    AccountLimitReached,
    /// `usbmuxd` is missing or not accepting connections.
    UsbmuxdUnavailable,
    /// USB, lockdown, or network interruption that may succeed when retried.
    Transient,
    /// No known signature matched.
    Unknown,
}

impl XtoolFailureClass {
    /// Returns the maximum number of install attempts for this failure class.
    #[must_use]
    pub const fn max_install_attempts(self) -> u32 {
        match self {
            Self::AnisetteServerBusy => ANISETTE_BUSY_INSTALL_ATTEMPTS_MAX,
            Self::Transient => TRANSIENT_INSTALL_ATTEMPTS_MAX,
            Self::AnisetteOrAuthServiceChanged
            | Self::AuthSessionInvalid
            | Self::UntrustedCertificate
            | Self::CertificateRevocationRequired
            | Self::DeviceLocked
            | Self::AccountLimitReached
            | Self::UsbmuxdUnavailable
            | Self::Unknown => 1,
        }
    }

    /// Returns whether running the same command again may succeed without user action.
    #[must_use]
    pub const fn is_transient(self) -> bool {
        self.max_install_attempts() > 1
    }

    /// Returns the command or action that resolves this failure, when one is known.
    ///
    /// `advisory` adds the fixed version for failures that an `xtool` update resolves.
    #[must_use]
    pub fn remedy(self, advisory: Option<&XtoolAdvisory>) -> Option<String> {
        let text = match self {
            Self::AnisetteOrAuthServiceChanged => {
                let command = advisory.map_or(DEFAULT_REMEDY, |known| known.remedy.as_str());
                let fixed = advisory
                    .and_then(|known| known.min_known_good.as_ref())
                    .map_or_else(String::new, |good| format!(" (fixed in {good})"));
                return Some(format!(
                    "Apple sign-in data service changed; run `{command}`{fixed}, \
                     then re-run `xdev run:ios -d`"
                ));
            }
            Self::AnisetteServerBusy => {
                "the Anisette sign-in server is temporarily busy; wait a few seconds and re-run `xdev run:ios -d`"
            }
            Self::AuthSessionInvalid => "run `xtoolbox xtool auth login`",
            Self::UntrustedCertificate => {
                "trust the developer certificate on the device in \
                 Settings → General → VPN & Device Management"
            }
            Self::CertificateRevocationRequired => {
                "No certificate was revoked. This computer may be missing the original signing key.\n\
                 Restore your xtool signing identity from backup if available.\n\
                 Revocation is permanent and can stop other apps signed with that certificate from opening."
            }
            Self::DeviceLocked => {
                "unlock the device, tap Trust if prompted, and keep it unlocked during install"
            }
            Self::AccountLimitReached => {
                "the Apple account reached its App ID, device, or installed-app limit; free \
                 accounts allow 10 App IDs per 7 days and 3 installed apps per device, so remove \
                 an app, wait for App IDs to expire, or use a paid developer account"
            }
            Self::UsbmuxdUnavailable => remedy::host_usbmuxd_remedy(),
            Self::Transient => "reconnect the USB cable, unlock the device, and try again",
            Self::Unknown => return None,
        };
        Some(text.to_owned())
    }
}

/// Classified `xtool` failure with a redacted single-line summary safe for errors and `--json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XtoolFailure {
    /// Actionable failure class.
    pub class: XtoolFailureClass,
    /// Most relevant output line, redacted and truncated.
    pub summary: String,
}

/// Classifies captured `xtool` output into an actionable [`XtoolFailure`].
#[must_use]
pub fn classify_xtool_install_failure(
    stderr: &[u8],
    stdout: &[u8],
    status_code: Option<i32>,
) -> XtoolFailure {
    let err_text = String::from_utf8_lossy(stderr);
    let out_text = String::from_utf8_lossy(stdout);
    let lower = format!("{err_text}\n{out_text}").to_ascii_lowercase();
    XtoolFailure {
        class: classify_lowercase_output(&lower),
        summary: summarize_output(&err_text, &out_text, status_code),
    }
}

// Explicit authentication failures take priority over a nested gateway error.
const AUTH_FAILURES: &[&str] = &[
    "not logged in",
    "logged out",
    "please log in",
    "auth login",
    "session expired",
    "session has expired",
    "token expired",
    "token has expired",
    "http 401",
    "status 401",
    "unauthorized",
    "two-factor",
    "verification code",
    "invalid credentials",
    "incorrect password",
    "invalid password",
    "apple id or password is incorrect",
    "incorrect apple id or password",
    "apple account or password is incorrect",
    "two factor",
    "http 403",
    "status 403",
];

/// Known output phrases, most specific first: a missing Anisette header also surfaces as an auth
/// error, and a locked device also surfaces as a lockdown error.
const PHRASES: &[(XtoolFailureClass, &[&str])] = &[
    (
        XtoolFailureClass::AnisetteOrAuthServiceChanged,
        &["x-apple-i-md", "developerapixcodeauthmiddleware"],
    ),
    (
        XtoolFailureClass::UntrustedCertificate,
        &[
            "explicitly trusted",
            "untrusted developer",
            "certificate is not trusted",
            "not trusted by the user",
        ],
    ),
    (
        XtoolFailureClass::DeviceLocked,
        &[
            "passwordprotected",
            "device is locked",
            "devicelocked",
            "passcode",
            "unlock the device",
            "unlock your",
            "pairingdialogresponsepending",
        ],
    ),
    (
        XtoolFailureClass::AccountLimitReached,
        &[
            "maximum number of",
            "maximum app id",
            "app id limit",
            "device limit",
            "maximumapplicationidentifier",
        ],
    ),
];

fn classify_lowercase_output(text: &str) -> XtoolFailureClass {
    use XtoolFailureClass as Class;
    if has_token(text, "2fa") || AUTH_FAILURES.iter().any(|phrase| text.contains(phrase)) {
        return Class::AuthSessionInvalid;
    }
    if is_anisette_server_busy(text) {
        return Class::AnisetteServerBusy;
    }
    for (class, phrases) in PHRASES {
        if phrases.iter().any(|phrase| text.contains(phrase)) {
            return *class;
        }
    }
    if text.lines().any(is_auth_service_line) {
        return Class::AnisetteOrAuthServiceChanged;
    }
    if text.lines().any(is_usbmuxd_unavailable_line) {
        return Class::UsbmuxdUnavailable;
    }
    if is_transient_output(text) {
        return Class::Transient;
    }
    Class::Unknown
}

fn is_anisette_server_busy(text: &str) -> bool {
    let busy_body = text.contains("server busy")
        || text.contains("\"result\":\"busy\"")
        || text.contains("\"result\": \"busy\"");
    if busy_body {
        return true;
    }
    let mentions_anisette = text.contains("anisette")
        || text.contains("ani.sidestore.io")
        || text.contains("/get_headers")
        || text.contains("/v3/client_info")
        || text.contains("/v3/provisioning_session");
    if !mentions_anisette {
        return false;
    }
    text.lines().any(is_transient_http_status_line)
        || [
            "too many requests",
            "rate limit",
            "service unavailable",
            "temporarily unavailable",
            "bad gateway",
            "gateway timeout",
            "timed out",
            "timeout",
            "connection reset",
            "connection refused",
            "connection closed",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
}

fn is_transient_http_status_line(line: &str) -> bool {
    ["429", "502", "503", "504"]
        .iter()
        .any(|code| has_token(line, code))
        && ["http", "status", "service", "response"]
            .iter()
            .any(|word| line.contains(word))
}

fn has_token(line: &str, token: &str) -> bool {
    line.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word == token)
}

fn is_auth_service_line(line: &str) -> bool {
    has_token(line, "gsa")
        || (has_token(line, "503")
            && ["http", "status", "service", "response"]
                .iter()
                .any(|word| line.contains(word)))
}

fn is_usbmuxd_unavailable_line(line: &str) -> bool {
    line.contains("usbmuxd")
        && [
            "connect",
            "refused",
            "no such file",
            "not running",
            "not found",
            "unavailable",
            "unreachable",
        ]
        .iter()
        .any(|word| line.contains(word))
}

fn is_transient_output(text: &str) -> bool {
    let app_group_race =
        text.contains("an application group with identifier") && text.contains("is not available");
    app_group_race
        || [
            "timed out",
            "timeout",
            "connection reset",
            "connection refused",
            "connection closed",
            "connection lost",
            "connection interrupted",
            "broken pipe",
            "lockdown",
            "device disconnected",
            "mux error",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
}

fn summarize_output(stderr: &str, stdout: &str, status_code: Option<i32>) -> String {
    let redacted = [redact_xtool_output(stderr), redact_xtool_output(stdout)];
    let mut meaningful = redacted
        .iter()
        .flat_map(|text| text.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != REDACTED_PLACEHOLDER);
    let first = meaningful.clone().next();
    meaningful
        .find(|line| line.starts_with("Error:"))
        .or(first)
        .map_or_else(
            || {
                status_code.map_or_else(
                    || "terminated by signal".to_owned(),
                    |code| format!("exit code {code}"),
                )
            },
            |line| line.chars().take(SUMMARY_CHARS_MAX).collect(),
        )
}

/// Redacts credentials, Anisette data, cookies, account emails, and opaque tokens line by line.
#[must_use]
pub fn redact_xtool_output(text: &str) -> String {
    let lines: Vec<String> = redact_sensitive_text(text)
        .lines()
        .map(|line| {
            if is_sensitive_xtool_line(line) {
                REDACTED_PLACEHOLDER.to_owned()
            } else {
                line.to_owned()
            }
        })
        .collect();
    lines.join("\n")
}

fn is_sensitive_xtool_line(line: &str) -> bool {
    const MARKERS: &[&str] = &["myacinfo", "scnt", "sessionid", "dsid", "machineid"];
    let lower = line.to_ascii_lowercase();
    let key = lower.replace(['_', '-', ' '], "");
    MARKERS.iter().any(|marker| key.contains(marker))
        || lower.contains("apple development:")
        || has_apple_header_value(&lower)
        || line.split_whitespace().any(is_email)
        || line
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ':' | '(' | ')'))
            .any(is_opaque_token)
}

/// Keeps bare header names such as `missing X-Apple-I-MD-M`, which carry the diagnosis.
fn has_apple_header_value(lower: &str) -> bool {
    lower.split("x-apple-").skip(1).any(|rest| {
        rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '-')
            .trim_start_matches(['"', '\'', ' '])
            .starts_with([':', '='])
    })
}

fn is_email(word: &str) -> bool {
    word.split_once('@')
        .is_some_and(|(user, domain)| !user.is_empty() && domain.contains('.'))
}

fn is_opaque_token(word: &str) -> bool {
    const TOKEN_CHARS_MIN: usize = 40;
    word.len() >= TOKEN_CHARS_MIN
        && !word.starts_with('/')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
        && word.bytes().any(|b| b.is_ascii_digit())
}

/// Tool paths and build state shared by one `xtool install` invocation.
#[derive(Debug, Clone, Copy)]
pub struct XtoolInstallContext<'a> {
    /// `xtool` executable.
    pub xtool_bin: &'a Path,
    /// `PATH` handed to `xtool`; empty inherits the current one.
    pub swift_path: &'a str,
    pub(crate) env: &'a EnvSnapshot,
    build_root: Option<&'a Path>,
    xtool_version: Option<&'a str>,
    cached_fingerprint: Option<&'a str>,
    rerun_reuses_build: bool,
    managed_install: bool,
    pub(crate) retry_backoff: Duration,
    stall_after: Duration,
    restarter: AppRestarter,
}

impl<'a> XtoolInstallContext<'a> {
    /// Creates a context without a build directory; failure logs go to the `xdev` cache.
    #[must_use]
    pub const fn new(xtool_bin: &'a Path, swift_path: &'a str, env: &'a EnvSnapshot) -> Self {
        Self {
            xtool_bin,
            swift_path,
            env,
            build_root: None,
            xtool_version: None,
            cached_fingerprint: None,
            rerun_reuses_build: false,
            managed_install: false,
            retry_backoff: DEFAULT_ANISETTE_RETRY_BACKOFF,
            stall_after: INSTALL_STALL,
            restarter: restart_running_app_over_dvt,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_retry_backoff(mut self, retry_backoff: Duration) -> Self {
        self.retry_backoff = retry_backoff;
        self
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_restarter(
        mut self,
        stall_after: Duration,
        restarter: AppRestarter,
    ) -> Self {
        self.stall_after = stall_after;
        self.restarter = restarter;
        self
    }

    /// Tie the installer to xdev's lifetime when running alongside Metro, even without a TTY.
    pub(crate) const fn with_managed_install(mut self) -> Self {
        self.managed_install = true;
        self
    }

    /// Replaces the `PATH` handed to `xtool`.
    #[must_use]
    pub const fn with_swift_path(mut self, swift_path: &'a str) -> Self {
        self.swift_path = swift_path;
        self
    }

    /// Writes failure logs to `<build_root>/logs`.
    #[must_use]
    pub const fn with_build_root(mut self, build_root: &'a Path) -> Self {
        self.build_root = Some(build_root);
        self
    }

    /// Sets the installed `xtool` version used to look up published advisories.
    #[must_use]
    pub const fn with_xtool_version(mut self, version: Option<&'a str>) -> Self {
        self.xtool_version = version;
        self
    }

    /// Marks the bundle as recorded in the build cache, so failures say the build is kept.
    pub(crate) fn with_cached_build(
        mut self,
        fingerprint: &'a str,
        options: &RunIosOptions,
    ) -> Self {
        self.cached_fingerprint = Some(fingerprint);
        self.rerun_reuses_build = rerun_reuses_build(options);
        self
    }

    /// Restarts the open copy of the app that holds up its own update, or says how to close it.
    ///
    /// iPadOS may refuse to end an app that is on screen, and then waits until the app leaves it.
    /// A launch request from the developer services does end it.
    fn release_stalled_install(&self, artifact: &Path, device: &DeviceSelector) {
        let Ok((executable, base_id)) = read_prebuilt_bundle_metadata(artifact) else {
            return;
        };
        let restarted = resolve_usb_launch_udid(device, self.env).map(|udid| {
            let bundle_id =
                resolve_xtool_bundle_identifier(self.xtool_bin, &base_id, self.swift_path);
            let target = DvtTarget {
                usbmuxd_socket: &resolve_usbmuxd_socket(self.env),
                udid: &udid,
                bundle_identifier: &bundle_id,
                launch_args: &[],
                timeout: RESTART_TIMEOUT,
            };
            (self.restarter)(&target, &executable)
        });
        let note = match restarted {
            Some(Ok(false)) => return,
            Some(Ok(true)) => format!(
                "{executable} is open on the device, which holds up its update; restarted it"
            ),
            Some(Err(_)) | None => format!(
                "the device is taking long; if {executable} is open there, close it so the install can finish"
            ),
        };
        drop(writeln!(std::io::stderr(), "[xtool install] {note}"));
    }

    /// Returns the cached-build notice after saving what the next run needs to find that build.
    pub(crate) fn keep_cached_build(&self) -> Option<String> {
        let fingerprint = self
            .cached_fingerprint
            .filter(|_| self.rerun_reuses_build)?;
        if let (Some(root), Some(version)) = (self.build_root, self.xtool_version) {
            // Only affects reuse after an xtool update; the install error matters more.
            drop(record_failed_install(root, fingerprint, version));
        }
        let short_fp = fingerprint.get(..8).unwrap_or(fingerprint);
        Some(format!(
            "Build is cached (fingerprint {short_fp}). Re-running `xdev run:ios -d` will skip the build."
        ))
    }

    fn write_failure_log(&self, failure: &XtoolFailure, run: &CapturedRun) -> Option<PathBuf> {
        let root = self
            .build_root
            .map(Path::to_path_buf)
            .or_else(|| resolve_cache_base(self.env))?;
        let logs = SafeOutputRoot::open_or_create(&root)
            .and_then(|root| root.open_subdir(Path::new("logs")))
            .ok()?;
        let path = logs.path().join(INSTALL_LOG_FILE);
        let body = format!(
            "class: {:?}\nstatus: {}\n\n--- stderr ---\n{}\n\n--- stdout ---\n{}\n",
            failure.class,
            run.status
                .map_or_else(|| "timed out".to_owned(), |status| status.to_string()),
            redact_xtool_output(&String::from_utf8_lossy(&run.stderr)),
            redact_xtool_output(&String::from_utf8_lossy(&run.stdout)),
        );
        StagedFile::write(&path, body.as_bytes()).ok()?;
        Some(path)
    }

    fn failure_error(&self, failure: &XtoolFailure, log: Option<&Path>) -> XdevError {
        let advisory = self
            .xtool_version
            .and_then(|version| find_xtool_advisory(self.env, version));
        let mut hints: Vec<String> = failure
            .class
            .remedy(advisory.as_ref())
            .into_iter()
            .collect();
        if failure.class == XtoolFailureClass::CertificateRevocationRequired {
            // Wrappers can put xtool on a private PATH. Offer that same binary for review.
            let tool = self
                .xtool_bin
                .to_str()
                .filter(|path| {
                    self.xtool_bin.is_absolute()
                        && path
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"/_.-".contains(&b))
                })
                .unwrap_or("xtool");
            hints.push(format!(
                "Review certificates without changing them: `{tool} ds certificates list`"
            ));
        }
        if let Some(path) = log {
            hints.push(format!("full log: {}", path.display()));
        }
        hints.extend(self.keep_cached_build());
        let error = if failure.class == XtoolFailureClass::CertificateRevocationRequired {
            XdevError::new(ErrorCode::SigningConfirmationRequired, &failure.summary)
        } else {
            XdevError::new(
                ErrorCode::IoError,
                format!("xtool install failed: {}", failure.summary),
            )
        };
        if hints.is_empty() {
            error
        } else {
            error.with_hint(hints.join("\n"))
        }
    }
}

// Only the SideStore-operated HTTPS endpoints from https://servers.sidestore.io/servers.json.
// Never take a replacement URL from a diagnostic, a remote list, or the app being installed.
const SIDESTORE_DEFAULT: &str = "https://ani.sidestore.io";
const SIDESTORE_APP: &str = "https://ani.sidestore.app";
const SIDESTORE_ZIP: &str = "https://ani.sidestore.zip";

/// Only switch on a gateway failure or timeout for the actual server in this attempt.
/// Other busy responses (including rate limits) keep the existing same-server backoff.
fn anisette_fallback(
    ctx: &XtoolInstallContext<'_>,
    current: Option<&str>,
    run: &CapturedRun,
) -> Option<&'static str> {
    if ctx.env.xtl_omnisette_url_set {
        return None;
    }
    let version = semver::Version::parse(ctx.xtool_version?).ok()?;
    if version.major != 1 || version < semver::Version::new(1, 26, 0) {
        return None;
    }
    let (server, next) = match current {
        None => (SIDESTORE_DEFAULT, SIDESTORE_APP),
        Some(SIDESTORE_APP) => (SIDESTORE_APP, SIDESTORE_ZIP),
        Some(_) => return None,
    };
    let prefix = format!("{server}/v3/");
    [&run.stderr, &run.stdout]
        .into_iter()
        .any(|output| {
            String::from_utf8_lossy(output)
                .lines()
                .any(|line| is_gateway_failure(line, &prefix))
        })
        .then_some(next)
}

fn is_gateway_failure(line: &str, prefix: &str) -> bool {
    let Some((request, reason)) = line.rsplit_once(" failed: ") else {
        return false;
    };
    let Some(path) = request
        .split_whitespace()
        .next_back()
        .and_then(|url| url.strip_prefix(prefix))
    else {
        return false;
    };
    if !matches!(path, "get_headers" | "client_info" | "provisioning_session") {
        return false;
    }
    let lower = reason.to_ascii_lowercase();
    if let Some(status) = lower.strip_prefix("http ") {
        return matches!(
            status.split(|c: char| !c.is_ascii_digit()).next(),
            Some("502" | "503" | "504")
        );
    }
    lower.contains("timed out") || lower.contains("timeout")
}

/// Failed `xtool install` attempt: its class decides whether another attempt is useful.
pub(crate) struct XtoolInstallError {
    pub(crate) class: XtoolFailureClass,
    pub(crate) fallback: Option<&'static str>,
    pub(crate) error: XdevError,
}

impl From<XdevError> for XtoolInstallError {
    fn from(error: XdevError) -> Self {
        Self {
            class: XtoolFailureClass::Unknown,
            fallback: None,
            error,
        }
    }
}

/// Runs `xtool install` once, reporting a failure as one classified line plus a log file.
pub(crate) fn run_xtool_install_attempt(
    ctx: &XtoolInstallContext<'_>,
    artifact_path: &Path,
    device: &DeviceSelector,
    server: Option<&str>,
) -> Result<(), XtoolInstallError> {
    let resolved = resolve_install_artifact_path(artifact_path, None);
    let mut cmd = Command::new(ctx.xtool_bin);
    if let Some(url) = server {
        cmd.env("XTL_OMNISETTE_URL", url);
    }
    cmd.arg("install");
    match device {
        DeviceSelector::Named(udid) => {
            cmd.args(["--udid", udid]);
        }
        DeviceSelector::Auto | DeviceSelector::Ask => {}
        DeviceSelector::GenericBuildOnly => return Ok(()),
    }
    cmd.arg(&resolved)
        .current_dir(resolved.parent().unwrap_or_else(|| Path::new(".")));
    if !ctx.swift_path.is_empty() {
        cmd.env("PATH", ctx.swift_path);
    }
    let mut next_beat = INSTALL_HEARTBEAT;
    let mut stall = InstallStall::new(ctx.stall_after);
    let run = capture(&mut cmd, ctx.managed_install, INSTALL_TIMEOUT, &mut |elapsed, stdout| {
        if stall.observe(elapsed, &stdout.last_line()) {
            ctx.release_stalled_install(&resolved, device);
        }
        if elapsed >= next_beat {
            drop(writeln!(
                std::io::stderr(),
                "[xtool install] still running ({}s elapsed); keep the device connected and unlocked, and the app closed",
                elapsed.as_secs()
            ));
            next_beat = next_beat.saturating_add(INSTALL_HEARTBEAT);
        }
    })
    .map_err(|err| XtoolInstallError {
        class: XtoolFailureClass::Unknown,
        fallback: None,
        error: XdevError::new(
            ErrorCode::IoError,
            format!("failed running {} install: {err}", ctx.xtool_bin.display()),
        ),
    })?;
    let failure = if let Some(cancelled) = install_cancellation(&run) {
        cancelled
    } else if run.status.is_some_and(|status| status.success()) {
        return Ok(());
    } else {
        classify_xtool_install_failure(
            &run.stderr,
            &run.stdout,
            run.status.and_then(|status| status.code()),
        )
    };
    let log = ctx.write_failure_log(&failure, &run);
    Err(XtoolInstallError {
        class: failure.class,
        fallback: if failure.class == XtoolFailureClass::AnisetteServerBusy {
            anisette_fallback(ctx, server, &run)
        } else {
            None
        },
        error: ctx.failure_error(&failure, log.as_deref()),
    })
}

/// xtool 1.27 exits successfully when its confirmation prompt reads EOF on our closed stdin.
/// The cancellation can share a line with the prompt or appear on the other stream.
fn install_cancellation(run: &CapturedRun) -> Option<XtoolFailure> {
    let output = [
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&run.stdout),
    ];
    let cancelled = output.iter().any(|text| {
        let last = text
            .trim_end()
            .rsplit(['\r', '\n'])
            .next()
            .unwrap_or_default();
        matches!(last.trim(), "Cancelled." | "Continue? (yes/no): Cancelled.")
    });
    if !cancelled {
        return None;
    }
    if let Some(list) = output.iter().find_map(|text| {
        text.rsplit_once("The following certificates must be revoked:")
            .map(|(_, list)| list)
    }) {
        Some(XtoolFailure {
            class: XtoolFailureClass::CertificateRevocationRequired,
            summary: format!(
                "Installation cancelled before signing. xtool needs permission to revoke {}.",
                certificate_summary(list)
            ),
        })
    } else {
        Some(XtoolFailure {
            class: XtoolFailureClass::Unknown,
            summary: "installation cancelled by xtool".to_owned(),
        })
    }
}

/// Only display dates we can parse. The rest of the prompt can contain account details.
fn certificate_summary(list: &str) -> String {
    let mut entries = list
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("- "));
    let Some(first) = entries.next() else {
        return "existing signing certificates".to_owned();
    };
    let count = entries.count().saturating_add(1);
    if count > 1 {
        return format!("{count} signing certificates");
    }
    let date = first.rsplit_once("(expires ").and_then(|(_, tail)| {
        let mut words = tail.split_whitespace();
        let day = words.next()?.parse::<u8>().ok()?;
        let month = words.next()?;
        let year = words.next()?.parse::<u16>().ok()?;
        let months = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        ((1..=31).contains(&day) && months.contains(&month) && (2000..=9999).contains(&year))
            .then(|| format!(" expiring {day} {month} {year}"))
    });
    format!("the signing certificate{}", date.unwrap_or_default())
}

/// Bounded output of a finished or timed-out child process.
pub(crate) struct CapturedRun {
    /// Exit status, or `None` when the process was killed at the timeout.
    pub(crate) status: Option<ExitStatus>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

/// Runs `cmd` with captured output, killing it after `timeout` and calling `on_wait` while it runs.
pub(crate) fn run_captured(
    cmd: &mut Command,
    timeout: Duration,
    on_wait: &mut dyn FnMut(Duration),
) -> std::io::Result<CapturedRun> {
    capture(cmd, false, timeout, &mut |elapsed, _| on_wait(elapsed))
}

fn capture(
    cmd: &mut Command,
    managed: bool,
    timeout: Duration,
    on_wait: &mut dyn FnMut(Duration, &TailReader),
) -> std::io::Result<CapturedRun> {
    cmd.env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut group;
    let mut direct;
    let child = if managed {
        group = crate::metro::ManagedChild::spawn(cmd)?;
        &mut group.child
    } else {
        direct = cmd.spawn()?;
        &mut direct
    };
    let stdout = TailReader::spawn(child.stdout.take());
    let stderr = TailReader::spawn(child.stderr.take());
    let started = Instant::now();
    let status = loop {
        if let Some(status) = retry_interrupted(|| child.try_wait())? {
            break Some(status);
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            drop(child.kill());
            drop(child.wait());
            break None;
        }
        on_wait(elapsed, &stdout);
        std::thread::sleep(POLL_INTERVAL);
    };
    Ok(CapturedRun {
        status,
        stdout: stdout.finish(),
        stderr: stderr.finish(),
    })
}

/// Background pipe reader keeping the last [`CAPTURE_BYTES_MAX`] bytes.
struct TailReader {
    bytes: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl TailReader {
    fn spawn(pipe: Option<impl Read + Send + 'static>) -> Self {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (sender, done) = mpsc::channel();
        let shared = Arc::clone(&bytes);
        std::thread::spawn(move || {
            let Some(mut pipe) = pipe else {
                return;
            };
            let mut buf = [0u8; 8192];
            while let Ok(count) = retry_interrupted(|| pipe.read(&mut buf)) {
                let Some(chunk) = buf.get(..count).filter(|chunk| !chunk.is_empty()) else {
                    break;
                };
                let mut tail = shared.lock().unwrap_or_else(PoisonError::into_inner);
                tail.extend_from_slice(chunk);
                let excess = tail.len().saturating_sub(CAPTURE_BYTES_MAX);
                tail.drain(..excess);
            }
            drop(sender);
        });
        Self { bytes, done }
    }

    /// Returns the end of the line being written; progress updates start over with `\r`.
    fn last_line(&self) -> String {
        let bytes = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        let line = bytes
            .rsplit(|byte| matches!(byte, b'\r' | b'\n'))
            .next()
            .unwrap_or_default();
        let start = line.len().saturating_sub(STATUS_BYTES_MAX);
        String::from_utf8_lossy(line.get(start..).unwrap_or_default()).into_owned()
    }

    fn finish(self) -> Vec<u8> {
        // The sender is dropped at end of file, so either result ends the wait.
        let _ = self.done.recv_timeout(DRAIN_TIMEOUT).ok();
        std::mem::take(&mut *self.bytes.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_dates_and_multiple_certificates_never_echo_names() {
        assert_eq!(
            certificate_summary("- Apple Development: Private (expires 1 Hidden 2030)"),
            "the signing certificate"
        );
        assert_eq!(
            certificate_summary("- Apple Development: A\n- Apple Development: B\nContinue?"),
            "2 signing certificates"
        );
        assert_eq!(
            certificate_summary("unknown"),
            "existing signing certificates"
        );
    }

    fn assert_classified(stderr: &str, expected: XtoolFailureClass) {
        use XtoolFailureClass as Class;
        let failure = classify_xtool_install_failure(stderr.as_bytes(), b"", Some(1));
        assert_eq!(failure.class, expected, "{stderr}");
        assert_eq!(
            failure.class.is_transient(),
            matches!(expected, Class::Transient | Class::AnisetteServerBusy),
            "{stderr}"
        );
        let expected_attempts = match expected {
            Class::AnisetteServerBusy => 3,
            Class::Transient => 2,
            _ => 1,
        };
        assert_eq!(
            failure.class.max_install_attempts(),
            expected_attempts,
            "{stderr}"
        );
    }

    #[test]
    fn classifies_install_failures_by_actionable_signature() {
        use XtoolFailureClass as Class;
        for (stderr, expected) in [
            (
                "Error: missing required header X-Apple-I-MD-M",
                Class::AnisetteOrAuthServiceChanged,
            ),
            (
                "3 XKit DeveloperAPIXcodeAuthMiddleware.intercept(_:body:) + 912",
                Class::AnisetteOrAuthServiceChanged,
            ),
            (
                "Error: GSA request failed: unexpected response",
                Class::AnisetteOrAuthServiceChanged,
            ),
            (
                "Error: HTTP status 503 from developerservices2.apple.com",
                Class::AnisetteOrAuthServiceChanged,
            ),
            (
                "Error: Not logged in. Run `xtool auth login`.",
                Class::AuthSessionInvalid,
            ),
            (
                "Error: Your session has expired. Please log in.",
                Class::AuthSessionInvalid,
            ),
            (
                "Error: GSA: two-factor authentication required",
                Class::AuthSessionInvalid,
            ),
            (
                "Error: profile has not been explicitly trusted by the user",
                Class::UntrustedCertificate,
            ),
            (
                "Error: lockdown error: PasswordProtected",
                Class::DeviceLocked,
            ),
            (
                "Error: You have reached the maximum number of App IDs",
                Class::AccountLimitReached,
            ),
            (
                "Error: could not connect to usbmuxd: No such file or directory",
                Class::UsbmuxdUnavailable,
            ),
            ("Error: lockdown receive timeout", Class::Transient),
            ("Error: Connection reset by peer", Class::Transient),
            (
                "Error: Error(code: 35, reason: Optional(\"An Application Group with Identifier 'group.XTL-67Y3DWNY2B.com.otalog.app' is not available. Please enter a different string.\"))",
                Class::Transient,
            ),
            ("Error: invalid Info.plist", Class::Unknown),
        ] {
            assert_classified(stderr, expected);
        }
    }

    #[test]
    fn classifies_anisette_server_busy_separately_from_service_changes() {
        use XtoolFailureClass as Class;
        for (stderr, expected) in [
            (
                "Error: Client error - cause description: 'Middleware of type 'DeveloperAPIXcodeAuthMiddleware' threw an error.', underlying error: POST https://ani.sidestore.io/v3/get_headers failed: HTTP 503. Details:\n{\"message\":\"server busy\",\"result\":\"Busy\"}",
                Class::AnisetteServerBusy,
            ),
            (
                "Error: POST https://ani.example.com/v3/get_headers failed: HTTP 503",
                Class::AnisetteServerBusy,
            ),
            (
                "Error: Client error - cause description: 'Middleware of type 'DeveloperAPIXcodeAuthMiddleware' threw an error.', underlying error: POST https://ani.sidestore.io/v3/get_headers failed: timed out",
                Class::AnisetteServerBusy,
            ),
            (
                "Error: Client error - cause description: 'Middleware of type 'DeveloperAPIXcodeAuthMiddleware' threw an error.', underlying error: POST https://ani.sidestore.io/v3/get_headers failed: DecodingError: keyNotFound CodingKeys(stringValue: \"X-Apple-I-MD-M\")",
                Class::AnisetteOrAuthServiceChanged,
            ),
            (
                "Error: Client error - cause description: 'Middleware of type 'DeveloperAPIXcodeAuthMiddleware' threw an error.', underlying error: POST https://ani.sidestore.io/v3/get_headers failed: HTTP 404",
                Class::AnisetteOrAuthServiceChanged,
            ),
        ] {
            assert_classified(stderr, expected);
        }
    }

    #[test]
    fn explicit_auth_failures_stop_even_with_a_gateway_error() {
        for reason in [
            "2FA required",
            "invalid credentials",
            "HTTP 401",
            "verification code",
        ] {
            let text =
                format!("POST https://ani.sidestore.io/v3/get_headers failed: HTTP 502, {reason}");
            assert_classified(&text, XtoolFailureClass::AuthSessionInvalid);
        }
    }

    #[test]
    fn failover_requires_a_matching_request_and_supported_xtool() {
        let env = EnvSnapshot::default();
        let fallback = |version, current, diagnostic: &str| {
            let ctx =
                XtoolInstallContext::new(Path::new("xtool"), "", &env).with_xtool_version(version);
            let run = CapturedRun {
                status: None,
                stdout: Vec::new(),
                stderr: diagnostic.as_bytes().to_vec(),
            };
            anisette_fallback(&ctx, current, &run)
        };
        let version = Some("1.26.0");
        let busy = "POST https://ani.sidestore.io/v3/get_headers failed: HTTP 502";
        assert_eq!(fallback(None, None, busy), None);
        assert_eq!(fallback(Some("1.25.1"), None, busy), None);
        assert_eq!(fallback(version, Some(SIDESTORE_APP), busy), None);
        for reason in [
            "timed out",
            "HTTPClientError.connectTimeout",
            "HTTP 504 Gateway Timeout",
        ] {
            let text = format!("GET https://ani.sidestore.io/v3/client_info failed: {reason}");
            assert_eq!(fallback(version, None, &text), Some(SIDESTORE_APP));
        }
        for diagnostic in [
            "POST https://ani.example.com/v3/get_headers failed: HTTP 502",
            "POST https://ani.sidestore.io/v3/get_headers failed: HTTP 429",
            "POST https://ani.sidestore.io/v3/get_headers failed: HTTP 5020",
            "POST https://ani.sidestore.io/v3/get_headers failed: HTTP 401\nError: timeout",
            "POST https://ani.sidestore.io/v3/other failed: HTTP 503",
        ] {
            assert_eq!(fallback(version, None, diagnostic), None, "{diagnostic}");
        }
    }

    #[cfg(unix)]
    mod runner {
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::time::Duration;

        use tempfile::TempDir;
        use xdev_core::error::XdevError;
        use xdev_core::model::DeviceSelector;

        use crate::build_common::{install_and_launch_app_in_context, install_with_retry};
        use crate::dvt_launch::{DvtLaunchError, DvtTarget};
        use crate::test_support::make_executable;
        use crate::toolchain::EnvSnapshot;
        use crate::xtool_install::XtoolInstallContext;

        struct Fixture {
            dir: TempDir,
            xtool: PathBuf,
            app: PathBuf,
            env: EnvSnapshot,
        }

        /// A mock `xtool` that records every call and runs `install_body` for `xtool install`.
        fn fixture(install_body: &str) -> Fixture {
            let dir = crate::test_support::canonical_tempdir().unwrap();
            let app = dir.path().join("Demo.app");
            fs::create_dir_all(&app).unwrap();
            fs::write(
                app.join("Info.plist"),
                "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.Demo</string><key>CFBundleExecutable</key><string>Demo</string></dict></plist>",
            )
            .unwrap();
            let xtool = dir.path().join("xtool");
            let calls = dir.path().join("calls.log");
            fs::write(
                &xtool,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = install ]; then\n{install_body}\nfi\n",
                    calls.display()
                ),
            )
            .unwrap();
            make_executable(&xtool).unwrap();
            let env = EnvSnapshot {
                usbmuxd_socket_address: Some(dir.path().join("absent.sock").display().to_string()),
                ..EnvSnapshot::default()
            };
            Fixture {
                dir,
                xtool,
                app,
                env,
            }
        }

        impl Fixture {
            fn install(&self) -> Result<(), XdevError> {
                let build_root = self.dir.path().join("build");
                let ctx = XtoolInstallContext::new(&self.xtool, "", &self.env)
                    .with_build_root(&build_root)
                    .with_retry_backoff(Duration::ZERO);
                install_and_launch_app_in_context(
                    &ctx,
                    &self.app,
                    "com.example.Demo",
                    &DeviceSelector::Auto,
                    &[],
                    None,
                )
            }

            fn install_calls(&self) -> usize {
                fs::read_to_string(self.dir.path().join("calls.log"))
                    .unwrap()
                    .lines()
                    .filter(|line| *line == "install")
                    .count()
            }

            fn log(&self) -> PathBuf {
                self.dir.path().join("build/logs/xtool-install.log")
            }
        }

        fn read(path: &Path) -> String {
            fs::read_to_string(path).unwrap()
        }

        #[test]
        fn cancelled_revocation_stops_before_launch_even_on_exit_zero() {
            let fx = fixture(
                "echo 'The following certificates must be revoked:'; \
                 echo '- Apple Development: Private Name (expires tomorrow)'; \
                 printf 'Continue? (yes/no): Cancelled.\\n'; exit 0",
            );
            let err = fx.install().unwrap_err();
            assert_eq!(read(&fx.dir.path().join("calls.log")), "install\n");
            assert!(err.message().contains("cancelled"), "{err}");
            assert!(err.hint().unwrap().contains("signing identity"), "{err}");
            assert!(!err.to_string().contains("Private Name"));
            assert!(!read(&fx.log()).contains("Private Name"));
        }

        #[test]
        fn standalone_cancellation_on_stderr_is_not_a_successful_install() {
            let fx = fixture("echo 'Cancelled.' >&2; exit 0");
            let err = fx.install().unwrap_err();
            assert!(err.message().contains("cancelled"), "{err}");
            assert_eq!(fx.install_calls(), 1);
        }

        #[test]
        fn earlier_cancellation_does_not_mask_a_completed_install() {
            let fx = fixture("echo 'Cancelled.'; echo 'Successfully installed!'; exit 0");
            fx.install().unwrap();
            assert_eq!(fx.install_calls(), 1);
        }

        #[test]
        fn permanent_failure_runs_once_and_reports_one_line_with_hint_and_log() {
            let fx = fixture(
                "echo 'Error: missing required header X-Apple-I-MD-M' >&2; echo '0  XKit frame one' >&2; echo '1  XKit frame two' >&2; exit 1",
            );
            let err = fx.install().unwrap_err();
            assert_eq!(fx.install_calls(), 1);
            assert!(err.message().contains("X-Apple-I-MD-M"), "{err}");
            assert!(!err.to_string().contains("XKit frame"), "{err}");
            let hint = err.hint().unwrap();
            assert!(hint.contains("`xtoolbox update xtool`"), "{hint}");
            assert!(hint.contains(fx.log().to_str().unwrap()), "{hint}");
            assert!(read(&fx.log()).contains("XKit frame two"));
        }

        #[test]
        fn sign_in_service_failure_names_the_fixed_version_and_the_rerun() {
            let mut fx = fixture("echo 'Error: missing X-Apple-I-MD-M' >&2; exit 1");
            let cache = fx.dir.path().join("xtoolbox-cache");
            fs::create_dir_all(&cache).unwrap();
            fs::write(
                cache.join("manifest.json"),
                r#"{"advisories":[{"component":"xtool","known_bad":"<1.26.0","min_known_good":"1.26.0","reason":"known Apple sign-in failure"}]}"#,
            )
            .unwrap();
            fx.env.xtoolbox_cache_dir = Some(cache);
            let ctx =
                XtoolInstallContext::new(&fx.xtool, "", &fx.env).with_xtool_version(Some("1.24.0"));
            let device = DeviceSelector::Auto;
            let err = install_and_launch_app_in_context(
                &ctx,
                &fx.app,
                "com.example.Demo",
                &device,
                &[],
                None,
            )
            .unwrap_err();
            let hint = err.hint().unwrap();
            assert!(
                hint.contains(
                    "run `xtoolbox update xtool` (fixed in 1.26.0), then re-run `xdev run:ios -d`"
                ),
                "{hint}"
            );
        }

        /// Simulates a device whose open app holds up its update until it is restarted.
        fn restart_open_app(
            target: &DvtTarget<'_>,
            executable: &str,
        ) -> Result<bool, DvtLaunchError> {
            assert_eq!(target.udid, "UDID-1");
            assert_eq!(target.bundle_identifier, "XTL-TEAM1.com.example.Demo");
            assert_eq!(executable, "Demo");
            fs::write(target.usbmuxd_socket.with_file_name("restarted"), "")?;
            Ok(true)
        }

        #[test]
        fn restarts_an_open_app_that_holds_up_its_own_update() {
            // Uploading takes long too, but restarting the app then would be pointless.
            let fx = fixture(
                "dir=$(dirname \"$0\"); printf '\\n[Installing]  50%%'; sleep 0.3; [ ! -e \"$dir/restarted\" ] || exit 1; printf '\\r[Installing] 100%%\\n[Verifying]  60%%'; for _ in $(seq 200); do [ ! -e \"$dir/restarted\" ] || exit 0; sleep 0.05; done; exit 1\nfi\nif [ \"$1\" = auth ]; then uname >/dev/null && echo '- Team ID: TEAM1'",
            );
            let ctx = XtoolInstallContext::new(&fx.xtool, "", &fx.env)
                .with_restarter(Duration::from_millis(100), restart_open_app);
            let device = DeviceSelector::Named("UDID-1".to_owned());
            install_with_retry(&ctx, &fx.app, &device).unwrap();
            assert!(fx.dir.path().join("restarted").exists());
        }

        #[test]
        fn transient_failure_is_retried_within_the_bound() {
            let fx = fixture(
                "[ -e \"$0.seen\" ] || { : > \"$0.seen\"; echo 'Error: lockdown receive timeout' >&2; exit 1; }",
            );
            fx.install().unwrap();
            assert_eq!(fx.install_calls(), 2);

            let fx = fixture("echo 'Error: Connection reset by peer' >&2; exit 1");
            fx.install().unwrap_err();
            assert_eq!(fx.install_calls(), 2);
        }

        #[test]
        fn anisette_server_busy_retries_up_to_three_times_and_gives_busy_hint() {
            let busy_output = "printf '%s\\n' \"Error: Client error - cause description: 'Middleware of type 'DeveloperAPIXcodeAuthMiddleware' threw an error.', underlying error: POST https://ani.sidestore.io/v3/get_headers failed: HTTP 503. Details:\" '{\"message\":\"server busy\",\"result\":\"Busy\"}' >&2; exit 1;";
            let fx = fixture(&format!(
                "count=0; [ -e \"$0.count\" ] && count=$(cat \"$0.count\"); count=$((count + 1)); echo \"$count\" > \"$0.count\"; if [ \"$count\" -lt 3 ]; then {busy_output} fi"
            ));
            fx.install().unwrap();
            assert_eq!(fx.install_calls(), 3);

            let fx = fixture(busy_output);
            let err = fx.install().unwrap_err();
            assert_eq!(fx.install_calls(), 3);
            let hint = err.hint().unwrap();
            assert!(
                hint.contains("Anisette sign-in server is temporarily busy"),
                "{hint}"
            );
            assert!(!hint.contains("xtoolbox update xtool"), "{hint}");
        }

        #[test]
        fn credentials_never_reach_the_error_or_the_log() {
            let fx = fixture(
                "printf '%s\\n' 'Error: request failed for leak1@example.com' 'X-Apple-I-MD: leak2' 'X-Apple-GS-Token=leak3' 'Cookie: leak4' 'myacinfo=leak5' 'scnt: leak6' 'sessionID=leak7' 'blob QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUleak8Zz09' 'kept diagnostic line' >&2; exit 1",
            );
            let err = fx.install().unwrap_err();
            let log = read(&fx.log());
            assert!(!err.to_string().contains("leak"), "{err}");
            assert!(!log.contains("leak"), "{log}");
            assert!(log.contains("kept diagnostic line"));
        }
    }
}
