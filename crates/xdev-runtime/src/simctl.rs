//! Pure `simctl`-contract runtime backend (`xtoolbox simctl` on Linux, `xcrun simctl` on `macOS`).
//!
//! Communicates exclusively via Apple's `simctl` CLI interface (`XTOOLBOX_SIMCTL`, `xtoolbox simctl`,
//! `simctl` on `PATH`, or `/usr/bin/xcrun simctl`) with zero coupling to simulator internals.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use plist::Value;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{DEFAULT_METRO_PORT, HostPlatform};
use xdev_core::overlay::{SafeOutputRoot, StagedFile, artifact_destination};
use xdev_core::simctl::{
    DEFAULT_LOG_STREAM_TIMEOUT_SECS, LOG_STREAM_TIMEOUT_SECS_MAX, ResolvedSimDevice,
    SIMCTL_JSON_BYTES_MAX, SimFullInventory, SimctlDriverFlavor, SimctlExitClass, TestOptions,
    XctestRunSummary, args_boot, args_bootstatus, args_clone, args_create, args_delete, args_erase,
    args_install, args_launch, args_list, args_log_stream, args_macos_log_stream,
    args_macos_xcodebuild_test_without_building, args_pair, args_shutdown, args_spawn, args_unpair,
    args_xctest_run, is_transient_launch_error, is_xcarchive_input, parse_launch_pid,
    parse_simctl_inventory_json, parse_xctest_output, parse_xsim_xctest_json,
    plan_simctl_command_args, render_junit_xml, resolve_sim_device,
};

use crate::build_common::{is_safe_internal_symlink, resolve_build_root};
use crate::metro::ManagedChild;
use crate::toolchain::EnvSnapshot;
use crate::usbmux::retry_interrupted;

/// Limit traversal of nested resources in an archived application.
const ARCHIVED_APP_DEPTH_MAX: usize = 64;

/// Maximum bounded attempts for transient `simctl launch` errors.
pub const SIMCTL_LAUNCH_RETRIES_MAX: u32 = 3;

/// Maximum bounded retries when Linux `execve` transiently returns `ETXTBSY`.
const SIMCTL_SPAWN_ETXTBSY_RETRIES_MAX: u32 = 8;

/// Maximum streamed log lines collected per `stream_logs` invocation.
pub const SIMCTL_LOG_LINES_MAX: usize = 10_000;

/// Maximum streamed log byte volume collected per `stream_logs` invocation (`4 MiB`).
pub const SIMCTL_LOG_BYTES_MAX: usize = 4 * 1024 * 1024;

/// Startup and final pipe-drain slack added above `--timeout` when waiting for `log stream`.
pub const LOG_STREAM_STARTUP_DRAIN_SLACK: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy)]
struct LogStreamBudget {
    timeout_secs: u64,
    max_lines: usize,
    drain_slack: Duration,
}

fn emit_stream_log_warnings(
    report: &SimLogReport,
    device: &str,
    stream_timeout_secs: u64,
    parent_wait: Duration,
    line_cap: usize,
    stderr: &mut dyn std::io::Write,
) {
    if report.timed_out {
        drop(writeln!(
            stderr,
            "warning: simulator log stream for `{device}` timed out after {}s ({stream_timeout_secs}s stream timeout + drain slack); returning {} collected line(s)",
            parent_wait.as_secs(),
            report.lines.len()
        ));
    }
    if report.truncated {
        drop(writeln!(
            stderr,
            "warning: simulator log stream for `{device}` was truncated at the {line_cap}-line / {SIMCTL_LOG_BYTES_MAX}-byte cap"
        ));
    }
}

/// Maximum stderr bytes buffered from a `simctl` subprocess (`1 MiB`).
const SIMCTL_STDERR_BYTES_MAX: usize = 1_048_576;

/// Maximum normal `simctl` stdout capture size (`16 MiB`).
const SIMCTL_STDOUT_BYTES_MAX: usize = SIMCTL_JSON_BYTES_MAX;

/// Includes long `XCTest` suites. Log streaming uses the caller's shorter deadline.
const TOOL_TIMEOUT: Duration = Duration::from_secs(3600);

/// Maximum directory depth scanned when auto-discovering `.xctest` / runner `.app` bundles.
const BUNDLE_SCAN_DEPTH_MAX: usize = 4;

/// Maximum number of directory entries examined during product discovery.
const BUNDLE_SCAN_ENTRIES_MAX: usize = 65_536;

/// Maximum `llvm-cov` LCOV output size accepted in memory (`16 MiB`).
const LCOV_BYTES_MAX: usize = 16 * 1024 * 1024;

/// Host loopback ports that an isolated Linux simulator may reach, read when it boots.
const ENV_ALLOW_HOST_PORTS: &str = "XSIM_ALLOW_HOST_PORTS";

/// Resolved `simctl` backend executable and invocation context.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimctlBackend {
    /// Executable program path (`simctl`, `xtoolbox`, or `/usr/bin/xcrun`).
    pub program: PathBuf,
    /// Leading arguments before the `simctl` subcommand (for example `["simctl"]`).
    pub base_args: Vec<String>,
    /// Driver flavor selected during discovery.
    pub driver: SimctlDriverFlavor,
    /// Explicit `XTOOLBOX_*` and allowed host port environment for `xtoolbox simctl`.
    pub env_overrides: BTreeMap<String, String>,
}

/// Captured bounded output of one `simctl` subprocess invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimctlCommandOutput {
    /// Process exit status code.
    pub exit_code: i32,
    /// Classified Apple `simctl` exit code category.
    pub exit_class: SimctlExitClass,
    /// Captured `stdout` text.
    pub stdout: String,
    /// Captured `stderr` text.
    pub stderr: String,
}

/// Result returned by [`SimctlBackend::boot_if_needed`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimBootReport {
    /// Target simulator identifier passed to `simctl`.
    pub device: String,
    /// Whether the simulator was already booted (`simctl boot` exit `149`).
    pub already_booted: bool,
    /// Status summary from `simctl bootstatus <device> -b`.
    pub bootstatus_output: String,
}

/// Result returned by [`SimctlBackend::shutdown_device`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimShutdownReport {
    /// Target simulator identifier.
    pub device: String,
    /// Whether the simulator was already shutdown (`simctl shutdown` exit `149`).
    pub already_shutdown: bool,
}

/// Result returned by [`SimctlBackend::clone_device`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimCloneReport {
    /// Source simulator identifier.
    pub source_device: String,
    /// Requested new simulator name.
    pub new_name: String,
    /// Newly created simulator `UDID`.
    pub cloned_udid: String,
}

/// Result returned by [`SimctlBackend::pair_devices`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimPairReport {
    /// Paired `watchOS` simulator identifier.
    pub watch_device: String,
    /// Paired `iOS` companion simulator identifier.
    pub phone_device: String,
    /// Newly created pair `UDID`.
    pub pair_udid: String,
}

/// Result returned by [`SimctlBackend::unpair_devices`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimUnpairReport {
    /// Unpaired pair `UDID`.
    pub pair_udid: String,
    /// Always `true` on success.
    pub unpaired: bool,
}

/// Result returned by [`SimctlBackend::launch_app`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimLaunchReport {
    /// Target simulator identifier.
    pub device: String,
    /// Launched application `CFBundleIdentifier`.
    pub bundle_id: String,
    /// Parsed guest process ID when emitted by `simctl launch`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Number of launch attempts performed (`1..=SIMCTL_LAUNCH_RETRIES_MAX`).
    pub attempts: u32,
    /// Redacted stdout emitted by `simctl launch`.
    pub stdout: String,
}

/// Bounded log capture returned by [`SimctlBackend::stream_logs`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimLogReport {
    /// Target simulator identifier.
    pub device: String,
    /// Collected log lines (up to [`SIMCTL_LOG_LINES_MAX`]).
    pub lines: Vec<String>,
    /// Whether output was capped by line or byte ceilings.
    pub truncated: bool,
    /// Whether log capture hit the wall-clock timeout bound cleanly.
    pub timed_out: bool,
}

/// Full execution report returned by [`SimctlBackend::run_xctest`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct XctestReport {
    /// Whether the test suite completed cleanly with zero failures.
    pub passed: bool,
    /// Resolved simulator device used to run the suite.
    pub simulator: ResolvedSimDevice,
    /// Selected test plan, executable or bundle path.
    pub xctest_bundle: PathBuf,
    /// Parsed `XCTest` / `XCUITest` summary and individual test case results.
    pub summary: XctestRunSummary,
    /// Redacted test runner `stdout` + `stderr` log.
    pub raw_output: String,
    /// Collected `.profraw` profile files when coverage was enabled.
    pub profraw_files: Vec<PathBuf>,
    /// Merged `.profdata` file generated via `llvm-profdata`, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profdata_path: Option<PathBuf>,
    /// Exported `LCOV` coverage report generated via `llvm-cov`, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lcov_path: Option<PathBuf>,
    /// Written `JUnit` XML report path when `--junit-out` was supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub junit_path: Option<PathBuf>,
    /// Result directory written by the runner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_bundle: Option<PathBuf>,
    /// Non-fatal diagnostic warnings (for example optional `llvm-profdata` absent).
    pub warnings: Vec<String>,
}

impl SimctlBackend {
    /// Discovers the active `simctl` backend in strict priority order:
    /// `XTOOLBOX_SIMCTL` -> `xtoolbox simctl` -> `simctl` on `PATH` -> `/usr/bin/xcrun simctl` (`macOS`).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when `XTOOLBOX_SIMCTL` points to a missing path or no `simctl`
    /// implementation is available.
    pub fn discover(host: HostPlatform, env: &EnvSnapshot) -> Result<Self, XdevError> {
        if let Some(explicit) = &env.xtoolbox_simctl
            && !explicit.as_os_str().is_empty()
        {
            if !explicit.is_file() {
                return Err(XdevError::new(
                    ErrorCode::ProjectNotFound,
                    format!(
                        "`XTOOLBOX_SIMCTL` points to missing executable: {}",
                        explicit.display()
                    ),
                ));
            }
            if explicit.file_name() == Some(OsStr::new("xcrun")) {
                return Ok(Self::for_macos_xcrun(explicit.clone()));
            }
            if explicit
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "xtoolbox")
            {
                return Ok(Self {
                    program: explicit.clone(),
                    base_args: vec!["simctl".to_owned()],
                    driver: SimctlDriverFlavor::Xtoolbox,
                    env_overrides: collect_xtoolbox_env(env),
                });
            }
            return Ok(Self {
                program: explicit.clone(),
                base_args: Vec::new(),
                driver: SimctlDriverFlavor::Direct,
                env_overrides: collect_xtoolbox_env(env),
            });
        }

        let search_dirs = search_dirs_from_env(env);
        if let Some(xtoolbox) = find_executable_in_dirs(&search_dirs, "xtoolbox") {
            return Ok(Self {
                program: xtoolbox,
                base_args: vec!["simctl".to_owned()],
                driver: SimctlDriverFlavor::Xtoolbox,
                env_overrides: collect_xtoolbox_env(env),
            });
        }

        if let Some(simctl) = find_executable_in_dirs(&search_dirs, "simctl") {
            return Ok(Self {
                program: simctl,
                base_args: Vec::new(),
                driver: SimctlDriverFlavor::Direct,
                env_overrides: collect_xtoolbox_env(env),
            });
        }

        if host == HostPlatform::MacOs {
            let xcrun = PathBuf::from("/usr/bin/xcrun");
            if xcrun.is_file() {
                return Ok(Self::for_macos_xcrun(xcrun));
            }
        }

        Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            "no `simctl` driver found (checked XTOOLBOX_SIMCTL, xtoolbox, simctl on PATH, and /usr/bin/xcrun)",
        )
        .with_hint("install `xtoolbox` with `xsim` on Linux, set `XTOOLBOX_SIMCTL`, or run on macOS with Xcode"))
    }

    /// Lets simulators booted through this backend reach the host's loopback TCP `port`.
    ///
    /// Linux simulators are isolated from the host, so a dev server port must be named at boot.
    /// macOS simulators share the host's network and need nothing.
    pub fn allow_host_port(&mut self, port: u16) {
        if self.driver == SimctlDriverFlavor::Xcrun {
            return;
        }
        let ports = self
            .env_overrides
            .entry(ENV_ALLOW_HOST_PORTS.to_owned())
            .or_default();
        *ports = with_host_port(ports, port);
    }

    /// Constructs a backend targeting `xcrun simctl` on `macOS`.
    #[must_use]
    pub fn for_macos_xcrun(xcrun_path: PathBuf) -> Self {
        Self {
            program: xcrun_path,
            base_args: vec!["simctl".to_owned()],
            driver: SimctlDriverFlavor::Xcrun,
            env_overrides: BTreeMap::new(),
        }
    }

    /// Builds the full argument vector passed to [`Self::program`] for `simctl_args`.
    #[must_use]
    pub fn plan_args(&self, simctl_args: &[String]) -> Vec<String> {
        plan_simctl_command_args(self.driver, simctl_args)
    }

    /// Plans host-appropriate log stream arguments (`log <dev> stream` vs `spawn <dev> log stream`).
    #[must_use]
    pub fn plan_log_stream_args(
        &self,
        device: &str,
        predicate: Option<&str>,
        style: Option<&str>,
        timeout_secs: Option<u64>,
    ) -> Vec<String> {
        let inner = if self.driver == SimctlDriverFlavor::Xcrun {
            args_macos_log_stream(device, predicate, style)
        } else {
            args_log_stream(device, predicate, style, timeout_secs)
        };
        self.plan_args(&inner)
    }

    /// Queries the full simulator inventory (`simctl list --json`), bounded to `16 MiB`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if `simctl` fails, exceeds `16 MiB`, or emits invalid JSON.
    pub fn list_inventory(&self) -> Result<SimFullInventory, XdevError> {
        let args = args_list(None, false, true);
        let out = self.run_captured(&args, &BTreeMap::new(), SIMCTL_JSON_BYTES_MAX)?;
        if out.exit_code != 0 {
            return Err(simctl_cmd_error("list", "inventory", &out));
        }
        parse_simctl_inventory_json(out.stdout.as_bytes())
    }

    /// Boots `device` idempotently (treating exit `149` already-booted cleanly) and awaits
    /// readiness via `simctl bootstatus <device> -b`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if booting or `bootstatus -b` fails.
    pub fn boot_if_needed(&self, device: &str) -> Result<SimBootReport, XdevError> {
        let boot_out = self.run_with_state_retry(
            &args_boot(device),
            &BTreeMap::new(),
            SIMCTL_STDOUT_BYTES_MAX,
        )?;
        let already_booted = if boot_out.exit_code == 0 {
            false
        } else if boot_out.exit_class.is_already_booted(boot_out.diagnostic())
            && !transient_state(&boot_out)
        {
            true
        } else {
            return Err(simctl_cmd_error("boot", device, &boot_out));
        };

        Ok(SimBootReport {
            device: device.to_owned(),
            already_booted,
            bootstatus_output: self.boot_status(device, true)?,
        })
    }

    /// Wait for readiness, only starting a stopped simulator when requested.
    ///
    /// # Errors
    ///
    /// Returns an error if `simctl bootstatus` fails.
    pub fn boot_status(&self, device: &str, boot_if_needed: bool) -> Result<String, XdevError> {
        let out = self.run_with_state_retry(
            &args_bootstatus(device, boot_if_needed),
            &BTreeMap::new(),
            SIMCTL_STDOUT_BYTES_MAX,
        )?;
        if out.exit_code != 0 {
            return Err(simctl_cmd_error("bootstatus", device, &out));
        }
        Ok(redact_output(out.stdout.trim()))
    }

    /// Create one simulator using resolved profile and runtime identifiers.
    ///
    /// # Errors
    ///
    /// Returns an error if creation fails or the tool does not return a single UDID.
    pub fn create_device(
        &self,
        name: &str,
        device_type: &str,
        runtime: &str,
    ) -> Result<String, XdevError> {
        let out = self.run_captured(
            &args_create(name, device_type, runtime),
            &BTreeMap::new(),
            SIMCTL_STDOUT_BYTES_MAX,
        )?;
        if out.exit_code != 0 {
            return Err(simctl_cmd_error("create", name, &out));
        }
        let udid = out.stdout.trim();
        if udid.is_empty() || !udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "`simctl create` succeeded without returning a single UDID",
            )
            .with_hint("xdev sim list devices"));
        }
        Ok(udid.to_owned())
    }

    /// Delete a resolved simulator.
    ///
    /// # Errors
    ///
    /// Returns an error if `simctl delete` fails.
    pub fn delete_device(&self, udid: &str) -> Result<(), XdevError> {
        self.run_device_action("delete", udid, &args_delete(udid))
    }

    /// Erase a resolved simulator.
    ///
    /// # Errors
    ///
    /// Returns an error if `simctl erase` fails.
    pub fn erase_device(&self, udid: &str) -> Result<(), XdevError> {
        self.run_device_action("erase", udid, &args_erase(udid))
    }

    fn run_device_action(
        &self,
        action: &str,
        udid: &str,
        args: &[String],
    ) -> Result<(), XdevError> {
        let out = self.run_captured(args, &BTreeMap::new(), SIMCTL_STDOUT_BYTES_MAX)?;
        if out.exit_code != 0 {
            return Err(simctl_cmd_error(action, udid, &out));
        }
        Ok(())
    }

    /// Shuts down a simulator device idempotently (treating already-shutdown exit `149` cleanly).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if the device does not exist or shutdown fails.
    pub fn shutdown_device(&self, device: &str) -> Result<SimShutdownReport, XdevError> {
        let out = self.run_captured(
            &args_shutdown(device),
            &BTreeMap::new(),
            SIMCTL_STDOUT_BYTES_MAX,
        )?;
        if out.exit_code == 0 {
            return Ok(SimShutdownReport {
                device: device.to_owned(),
                already_shutdown: false,
            });
        }
        if out.exit_class.is_already_shutdown(out.diagnostic()) && !transient_state(&out) {
            return Ok(SimShutdownReport {
                device: device.to_owned(),
                already_shutdown: true,
            });
        }
        Err(simctl_cmd_error("shutdown", device, &out))
    }

    /// Clones `device` into a new simulator named `new_name`, returning the cloned `UDID`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if `new_name` is empty or `simctl clone` fails.
    pub fn clone_device(&self, device: &str, new_name: &str) -> Result<SimCloneReport, XdevError> {
        if new_name.trim().is_empty() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "cloned simulator name cannot be empty",
            ));
        }
        let out = self.run_captured(
            &args_clone(device, new_name),
            &BTreeMap::new(),
            SIMCTL_STDOUT_BYTES_MAX,
        )?;
        if out.exit_code != 0 {
            return Err(simctl_cmd_error("clone", device, &out));
        }
        let cloned_udid = redact_output(out.stdout.trim());
        if cloned_udid.is_empty() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("`simctl clone {device} {new_name}` succeeded without returning a UDID"),
            ));
        }
        Ok(SimCloneReport {
            source_device: device.to_owned(),
            new_name: new_name.to_owned(),
            cloned_udid,
        })
    }

    /// Pairs a `watchOS` simulator with an `iOS` companion simulator via `simctl pair`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if `simctl pair` fails or returns an empty pair `UDID`.
    pub fn pair_devices(
        &self,
        watch_device: &str,
        phone_device: &str,
    ) -> Result<SimPairReport, XdevError> {
        let out = self.run_captured(
            &args_pair(watch_device, phone_device),
            &BTreeMap::new(),
            SIMCTL_STDOUT_BYTES_MAX,
        )?;
        if out.exit_code != 0 {
            return Err(simctl_cmd_error("pair", watch_device, &out));
        }
        let pair_udid = redact_output(out.stdout.trim());
        if pair_udid.is_empty() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "`simctl pair` succeeded without returning a pair UDID",
            ));
        }
        Ok(SimPairReport {
            watch_device: watch_device.to_owned(),
            phone_device: phone_device.to_owned(),
            pair_udid,
        })
    }

    /// Unpairs an existing Watch + iPhone simulator pair via `simctl unpair`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if `simctl unpair` fails.
    pub fn unpair_devices(&self, pair_udid: &str) -> Result<SimUnpairReport, XdevError> {
        let out = self.run_captured(
            &args_unpair(pair_udid),
            &BTreeMap::new(),
            SIMCTL_STDOUT_BYTES_MAX,
        )?;
        if out.exit_code != 0 {
            return Err(simctl_cmd_error("unpair", pair_udid, &out));
        }
        Ok(SimUnpairReport {
            pair_udid: pair_udid.to_owned(),
            unpaired: true,
        })
    }

    /// Install an app, an Xcode archive, or a Linux-supported unencrypted archive.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if the input is missing, unsupported or `simctl install` fails.
    pub fn install_app(&self, device: &str, app_path: &Path) -> Result<(), XdevError> {
        self.install_product(device, app_path).map(drop)
    }

    /// Install a simulator product and return the path passed to `simctl install`.
    ///
    /// # Errors
    ///
    /// Returns an error if the product is missing, ambiguous, unsafe or rejected by `simctl`.
    pub fn install_product(&self, device: &str, input: &Path) -> Result<PathBuf, XdevError> {
        let app_path = if is_xcarchive_input(input)? {
            resolve_xcarchive(input)?
        } else {
            input.to_path_buf()
        };
        let meta = fs::metadata(&app_path).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                XdevError::new(
                    ErrorCode::ProjectNotFound,
                    format!(
                        "simulator app bundle does not exist: {}",
                        app_path.display()
                    ),
                )
            } else {
                XdevError::io(&app_path, &err)
            }
        })?;
        let extension = app_path
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or_default();
        let bundle = meta.is_dir() && extension.eq_ignore_ascii_case("app");
        let archive = self.driver != SimctlDriverFlavor::Xcrun
            && meta.is_file()
            && (extension.eq_ignore_ascii_case("ipa") || extension.eq_ignore_ascii_case("zip"));
        if !bundle && !archive {
            let expected = if self.driver == SimctlDriverFlavor::Xcrun {
                "an .app or .xcarchive directory"
            } else {
                "an .app or .xcarchive directory or unencrypted .ipa or .zip file"
            };
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "simctl install requires {expected}, got {}",
                    app_path.display()
                ),
            ));
        }
        let out = self.run_with_state_retry(
            &args_install(device, &app_path),
            &BTreeMap::new(),
            SIMCTL_STDOUT_BYTES_MAX,
        )?;
        if out.exit_code != 0 {
            return Err(simctl_cmd_error("install", device, &out));
        }
        Ok(app_path)
    }

    /// Launches `bundle_id` on `device` with bounded retries on transient `FBSOpenApplicationService`
    /// / `FBSSystemService` failures.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if launch fails permanently or exhausts [`SIMCTL_LAUNCH_RETRIES_MAX`].
    pub fn launch_app(
        &self,
        device: &str,
        bundle_id: &str,
        launch_args: &[String],
        child_env: &BTreeMap<String, String>,
    ) -> Result<SimLaunchReport, XdevError> {
        let args = args_launch(device, bundle_id, launch_args);
        let mut last_err: Option<XdevError> = None;

        for attempt in 1..=SIMCTL_LAUNCH_RETRIES_MAX {
            let out = self.run_captured(&args, child_env, SIMCTL_STDOUT_BYTES_MAX)?;
            if out.exit_code == 0 {
                let pid = parse_launch_pid(&out.stdout);
                return Ok(SimLaunchReport {
                    device: device.to_owned(),
                    bundle_id: bundle_id.to_owned(),
                    pid,
                    attempts: attempt,
                    stdout: redact_output(out.stdout.trim()),
                });
            }

            let err = simctl_cmd_error("launch", device, &out);
            if attempt < SIMCTL_LAUNCH_RETRIES_MAX
                && (is_transient_launch_error(out.exit_code, out.diagnostic())
                    || transient_state(&out))
            {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(
                    40_u64.saturating_mul(u64::from(attempt)),
                ));
                continue;
            }
            return Err(err);
        }

        Err(last_err.unwrap_or_else(|| {
            XdevError::new(
                ErrorCode::IoError,
                format!("simctl launch {bundle_id} failed"),
            )
        }))
    }

    /// Streams unified logs from `device` with bounded line, byte, and timeout ceilings.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when `simctl` cannot spawn or exits non-zero before timeout.
    /// Streams bounded simulator logs via `simctl spawn <device> log stream`, printing any
    /// timeout or truncation warnings to `stderr`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when spawning `simctl` or reading its pipes fails.
    pub fn stream_logs(
        &self,
        device: &str,
        predicate: Option<&str>,
        style: Option<&str>,
        timeout_secs: u64,
        max_lines: usize,
    ) -> Result<SimLogReport, XdevError> {
        let mut stderr = std::io::stderr();
        self.stream_logs_with_stderr(
            device,
            predicate,
            style,
            timeout_secs,
            max_lines,
            Some(&mut stderr),
        )
    }

    /// Streams bounded simulator logs via `simctl spawn <device> log stream` with an optional
    /// diagnostic `stderr` sink for timeout/truncation warnings (omitted in `--json` mode).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when spawning `simctl` or reading its pipes fails.
    pub fn stream_logs_with_stderr(
        &self,
        device: &str,
        predicate: Option<&str>,
        style: Option<&str>,
        timeout_secs: u64,
        max_lines: usize,
        stderr: Option<&mut dyn std::io::Write>,
    ) -> Result<SimLogReport, XdevError> {
        self.stream_logs_with_budget(
            device,
            predicate,
            style,
            LogStreamBudget {
                timeout_secs,
                max_lines,
                drain_slack: LOG_STREAM_STARTUP_DRAIN_SLACK,
            },
            stderr,
        )
    }

    fn stream_logs_with_budget(
        &self,
        device: &str,
        predicate: Option<&str>,
        style: Option<&str>,
        budget: LogStreamBudget,
        stderr: Option<&mut dyn std::io::Write>,
    ) -> Result<SimLogReport, XdevError> {
        let bounded_timeout = if budget.timeout_secs == 0 {
            DEFAULT_LOG_STREAM_TIMEOUT_SECS
        } else {
            budget.timeout_secs.min(LOG_STREAM_TIMEOUT_SECS_MAX)
        };
        let line_cap = budget.max_lines.clamp(1, SIMCTL_LOG_LINES_MAX);
        let full_args = self.plan_log_stream_args(device, predicate, style, Some(bounded_timeout));
        let child = self.spawn_piped(&full_args, &BTreeMap::new())?;
        let parent_wait = Duration::from_secs(bounded_timeout).saturating_add(budget.drain_slack);
        let report = collect_streamed_logs(child, device, line_cap, parent_wait)?;
        if let Some(err_out) = stderr {
            emit_stream_log_warnings(
                &report,
                device,
                bounded_timeout,
                parent_wait,
                line_cap,
                err_out,
            );
        }
        Ok(report)
    }

    /// Executes an `XCTest` / `XCUITest` bundle on a resolved simulator with optional coverage
    /// (`SIMCTL_CHILD_LLVM_PROFILE_FILE`, `.profraw` -> `.profdata` -> `LCOV`) and `JUnit` XML.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if device resolution, booting, bundle discovery, `simctl` invocation,
    /// or writing requested report files fails.
    pub fn run_xctest(
        &self,
        options: &TestOptions,
        env: &EnvSnapshot,
    ) -> Result<XctestReport, XdevError> {
        let inventory = self.list_inventory()?;
        let simulator = resolve_sim_device(&inventory, &options.device, options.os, options.arch)?;
        let product = resolve_xctest_bundle(options, env)?;
        prepare_test_outputs(&product, options)?;
        let device = &simulator.device.udid;
        self.boot_if_needed(device)?;
        let mut runner = options.clone();
        let junit = prepare_report(&mut runner.junit_out)?;
        let lcov = prepare_report(&mut runner.lcov_out)?;
        let args = self.test_command(device, &product, &runner, env)?;
        let mut child_env = BTreeMap::new();
        let coverage = if options.wants_coverage() {
            let ctx = prepare_coverage_dir(&options.project_dir, env)?;
            child_env.insert("SIMCTL_CHILD_LLVM_PROFILE_FILE".to_owned(), ctx.2.clone());
            Some(ctx)
        } else {
            None
        };
        let out = self.capture_args(&args, &child_env, SIMCTL_STDOUT_BYTES_MAX)?;
        let combined = combine_runner_output(&out.stdout, &out.stderr);
        let summary = read_test_summary(&out.stdout, &combined, options, self.driver)?;
        if out.exit_code != 0
            && summary.total == 0
            && matches!(
                out.exit_class,
                SimctlExitClass::InvalidDevice
                    | SimctlExitClass::Usage
                    | SimctlExitClass::InvalidState
            )
        {
            return Err(simctl_cmd_error("test", device, &out));
        }
        let direct_junit = finish_report(junit, options.junit_out.as_deref())?;
        let direct_lcov = finish_report(lcov, options.lcov_out.as_deref())?;
        let mut report = XctestReport {
            passed: out.exit_code == 0
                && summary.suite_passed
                && !combined.contains("__zero_events__"),
            simulator,
            xctest_bundle: product,
            summary,
            raw_output: redact_output(&combined),
            profraw_files: Vec::new(),
            profdata_path: None,
            lcov_path: direct_lcov,
            junit_path: direct_junit,
            result_bundle: options.result_bundle.clone().filter(|dir| dir.is_dir()),
            warnings: Vec::new(),
        };
        report.complete(options, env, coverage)?;
        Ok(report)
    }

    fn test_command(
        &self,
        device: &str,
        product: &Path,
        options: &TestOptions,
        env: &EnvSnapshot,
    ) -> Result<Vec<String>, XdevError> {
        if self.driver != SimctlDriverFlavor::Xcrun {
            let plan = linux_test_plan(product, &resolve_build_root(&options.project_dir, env))?;
            let args = args_xctest_run(device, &plan, options, env.xtoolbox_darwin_sdk.as_deref());
            return Ok(self.plan_args(&args));
        }
        if is_test_plan(product) {
            return Ok(args_macos_xcodebuild_test_without_building(
                device, product, options,
            ));
        }
        if !options.only_testing.is_empty()
            || !options.skip_testing.is_empty()
            || options.result_bundle.is_some()
        {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "macOS test filters and result bundles require an .xctestrun plan",
            ));
        }
        let bundle = if product.extension().is_some_and(|ext| ext == "app") {
            self.install_app(device, product)?;
            test_plugins(product)
                .into_iter()
                .next()
                .unwrap_or_else(|| product.to_path_buf())
        } else {
            product.to_path_buf()
        };
        Ok(self.plan_args(&args_spawn(
            device,
            "xctest",
            &[bundle.display().to_string()],
        )))
    }

    fn spawn_piped(
        &self,
        full_args: &[String],
        child_env: &BTreeMap<String, String>,
    ) -> Result<ManagedChild, XdevError> {
        let mut cmd = Command::new(&self.program);
        cmd.args(full_args);
        for (k, v) in &self.env_overrides {
            cmd.env(k, v);
        }
        for (k, v) in child_env {
            let env_key = if k.starts_with("SIMCTL_CHILD_") {
                k.clone()
            } else {
                format!("SIMCTL_CHILD_{k}")
            };
            cmd.env(env_key, v);
        }
        spawn_tool(&mut cmd)
    }

    fn run_with_state_retry(
        &self,
        args: &[String],
        child_env: &BTreeMap<String, String>,
        limit: usize,
    ) -> Result<SimctlCommandOutput, XdevError> {
        let mut out = self.run_captured(args, child_env, limit)?;
        for attempt in 1..SIMCTL_LAUNCH_RETRIES_MAX {
            if !transient_state(&out) {
                break;
            }
            thread::sleep(Duration::from_millis(100 * u64::from(attempt)));
            out = self.run_captured(args, child_env, limit)?;
        }
        Ok(out)
    }

    pub(crate) fn rpc_command(&self, args: &[&str]) -> Result<String, XdevError> {
        let arguments: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let op = args.first().copied().unwrap_or_default();
        let out = if op == "boot" && !args.contains(&"--fresh") {
            self.run_with_state_retry(&arguments, &BTreeMap::new(), SIMCTL_STDOUT_BYTES_MAX)?
        } else {
            self.run_captured(&arguments, &BTreeMap::new(), SIMCTL_STDOUT_BYTES_MAX)?
        };
        if out.exit_code != 0 {
            return Err(simctl_cmd_error(op, "RPC", &out));
        }
        Ok(out.stdout)
    }

    fn run_captured(
        &self,
        simctl_args: &[String],
        child_env: &BTreeMap<String, String>,
        max_stdout_bytes: usize,
    ) -> Result<SimctlCommandOutput, XdevError> {
        self.capture_args(&self.plan_args(simctl_args), child_env, max_stdout_bytes)
    }

    fn capture_args(
        &self,
        args: &[String],
        child_env: &BTreeMap<String, String>,
        max_stdout_bytes: usize,
    ) -> Result<SimctlCommandOutput, XdevError> {
        let child = self.spawn_piped(args, child_env)?;
        let capture = capture_tool(child, max_stdout_bytes, &self.program)?;
        let exit_code = capture.status.and_then(|status| status.code()).unwrap_or(1);
        Ok(SimctlCommandOutput {
            exit_code,
            exit_class: SimctlExitClass::from_code(exit_code),
            stdout: String::from_utf8_lossy(&capture.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&capture.stderr).into_owned(),
        })
    }
}

impl SimctlCommandOutput {
    fn diagnostic(&self) -> &str {
        if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        }
    }
}

fn transient_state(out: &SimctlCommandOutput) -> bool {
    if !matches!(
        out.exit_class,
        SimctlExitClass::InvalidState | SimctlExitClass::Other(_)
    ) {
        return false;
    }
    let text = out.diagnostic().to_ascii_lowercase();
    [
        "state: booting",
        "state: creating",
        "state: shutting down",
        "device is booting",
        "device is not yet booted",
        "device is not ready",
        "connection was invalidated",
        "service is temporarily unavailable",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

pub(crate) fn redact_output(text: &str) -> String {
    use xdev_core::debug::{REDACTED_PLACEHOLDER, redact_sensitive_text};
    let mut in_key = false;
    let mut output = String::new();
    for (index, line) in text.lines().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        let lower = line.to_ascii_lowercase();
        in_key |= lower.contains("-----begin");
        if in_key
            || [
                "authorization",
                "bearer ",
                "token",
                "cookie",
                "2fa",
                "verification code",
                "private key",
                "private-key",
                "apple id",
                "appleid",
                "passcode",
                "provisioning_profile",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
        {
            output.push_str(REDACTED_PLACEHOLDER);
        } else {
            output.push_str(&redact_sensitive_text(line));
        }
        if lower.contains("-----end") {
            in_key = false;
        }
    }
    output
}

fn spawn_tool(cmd: &mut Command) -> Result<ManagedChild, XdevError> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    spawn_with_retry(|| ManagedChild::spawn(cmd)).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!(
                "failed spawning {}: {err}",
                Path::new(cmd.get_program()).display()
            ),
        )
    })
}

fn spawn_with_retry<T>(mut spawn: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 1..SIMCTL_SPAWN_ETXTBSY_RETRIES_MAX {
        match spawn() {
            Ok(child) => return Ok(child),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ExecutableFileBusy | ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err),
        }
    }
    spawn()
}

#[derive(Default)]
struct Capture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    status: Option<ExitStatus>,
    truncated: bool,
    timed_out: bool,
}

fn capture_tool(child: ManagedChild, limit: usize, program: &Path) -> Result<Capture, XdevError> {
    let capture = capture_pipes(child, limit, None, TOOL_TIMEOUT)?;
    if capture.timed_out {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("{} timed out", program.display()),
        ));
    }
    if capture.truncated {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("{} stdout exceeded {limit} byte limit", program.display()),
        ));
    }
    Ok(capture)
}

fn nonblocking_pipe<R: Read + AsFd>(pipe: Option<R>) -> std::io::Result<R> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    let pipe = pipe.ok_or(ErrorKind::BrokenPipe)?;
    let flags = retry_interrupted(|| fcntl_getfl(&pipe).map_err(Into::into))?;
    retry_interrupted(|| fcntl_setfl(&pipe, flags | OFlags::NONBLOCK).map_err(Into::into))?;
    Ok(pipe)
}

fn read_chunk(pipe: &mut impl Read, bytes: &mut Vec<u8>, cap: usize) -> std::io::Result<bool> {
    let mut buf = [0_u8; 16384];
    match retry_interrupted(|| pipe.read(&mut buf)) {
        Ok(n) => {
            let copy = n.min(cap.saturating_sub(bytes.len()));
            bytes.extend_from_slice(buf.get(..copy).ok_or(ErrorKind::InvalidData)?);
            Ok(n != 0)
        }
        Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(err) => Err(err),
    }
}

// Poll both pipes fairly. Waiting for EOF or joining blocking readers would let
// a grandchild holding either descriptor defeat the deadline.
fn capture_pipes(
    mut process: ManagedChild,
    limit: usize,
    max_lines: Option<usize>,
    timeout: Duration,
) -> Result<Capture, XdevError> {
    let io_error = |err| XdevError::new(ErrorCode::IoError, format!("tool capture failed: {err}"));
    let mut stdout = nonblocking_pipe(process.child.stdout.take()).map_err(io_error)?;
    let mut stderr = nonblocking_pipe(process.child.stderr.take()).map_err(io_error)?;
    let mut capture = Capture::default();
    let mut lines_left = max_lines;
    let start = Instant::now();
    while start.elapsed() < timeout {
        let before = capture.stdout.len();
        let read_out = read_chunk(&mut stdout, &mut capture.stdout, limit.saturating_add(1))
            .map_err(io_error)?;
        let read_err = read_chunk(&mut stderr, &mut capture.stderr, SIMCTL_STDERR_BYTES_MAX)
            .map_err(io_error)?;
        if let Some(left) = &mut lines_left {
            for (offset, byte) in capture
                .stdout
                .get(before..)
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                if *left == 0 {
                    capture.stdout.truncate(before.saturating_add(offset));
                    capture.truncated = true;
                    return Ok(capture);
                }
                if *byte == b'\n' {
                    *left = left.saturating_sub(1);
                }
            }
        }
        if capture.stdout.len() > limit {
            capture.stdout.truncate(limit);
            capture.truncated = true;
            return Ok(capture);
        }
        if capture.status.is_some() && !read_out && !read_err {
            return Ok(capture);
        }
        if capture.status.is_none() {
            capture.status = retry_interrupted(|| process.child.try_wait()).map_err(io_error)?;
            if capture.status.is_some() {
                // Stop inherited writers before draining the final buffered bytes.
                process.close_group();
            }
        }
        if !read_out && !read_err && capture.status.is_none() {
            thread::sleep(Duration::from_millis(5));
        }
    }
    capture.timed_out = true;
    Ok(capture)
}

fn collect_streamed_logs(
    child: ManagedChild,
    device: &str,
    max_lines: usize,
    timeout: Duration,
) -> Result<SimLogReport, XdevError> {
    let capture = capture_pipes(child, SIMCTL_LOG_BYTES_MAX, Some(max_lines), timeout)?;
    if let Some(status) = capture.status
        && !status.success()
    {
        let code = status.code().unwrap_or(1);
        let out = SimctlCommandOutput {
            exit_code: code,
            exit_class: SimctlExitClass::from_code(code),
            stdout: String::new(),
            stderr: String::from_utf8_lossy(&capture.stderr).into_owned(),
        };
        return Err(simctl_cmd_error("log stream", device, &out));
    }
    let raw = String::from_utf8_lossy(&capture.stdout);
    let lines = redact_output(&raw)
        .split('\n')
        .take(raw.lines().count())
        .map(str::to_owned)
        .collect();
    Ok(SimLogReport {
        device: device.to_owned(),
        lines,
        truncated: capture.truncated,
        timed_out: capture.timed_out,
    })
}

pub(crate) fn resolve_dev_client_app(input: &Path) -> Result<Option<PathBuf>, XdevError> {
    if is_xcarchive_input(input)? {
        return resolve_xcarchive(input).map(Some);
    }
    if input
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        let path: PathBuf = input.components().collect();
        let app = archive_directory(&path, None, ".app")?;
        validate_archived_app(&app)?;
        return Ok(Some(app));
    }
    Ok(None)
}

fn resolve_xcarchive(archive: &Path) -> Result<PathBuf, XdevError> {
    // A trailing slash or "/." would make symlink_metadata follow a linked archive root.
    let root: PathBuf = archive.components().collect();
    let mut dir = archive_directory(&root, None, ".xcarchive")?;
    for component in ["Products", "Applications"] {
        dir = archive_directory(&dir.join(component), Some(&dir), ".xcarchive")?;
    }
    let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
    let mut selected = None;
    for (index, entry) in entries.enumerate() {
        if index >= BUNDLE_SCAN_ENTRIES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                "too many entries in archive Products/Applications",
            ));
        }
        let path = entry.map_err(|err| XdevError::io(&dir, &err))?.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            continue;
        }
        let app = archive_directory(&path, Some(&dir), ".xcarchive")?;
        if selected.replace(app).is_some() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "multiple .app bundles in .xcarchive Products/Applications",
            )
            .with_hint("pass the desired .app directory directly"));
        }
    }
    let app = selected.ok_or_else(missing_archived_app)?;
    if app.to_str().is_none() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "archived .app path must be UTF-8",
        ));
    }
    validate_archived_app(&app)?;
    Ok(app)
}

fn missing_archived_app() -> XdevError {
    XdevError::new(
        ErrorCode::InvalidArgument,
        "no .app bundle in .xcarchive Products/Applications",
    )
}

fn archive_directory(
    path: &Path,
    parent: Option<&Path>,
    context: &str,
) -> Result<PathBuf, XdevError> {
    let meta = fs::symlink_metadata(path).map_err(|err| {
        if parent.is_some() && err.kind() == ErrorKind::NotFound {
            missing_archived_app()
        } else {
            XdevError::io(path, &err)
        }
    })?;
    if !meta.is_dir() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "expected a directory, found a symlink or non-directory in {context}: {}",
                path.display()
            ),
        ));
    }
    let canonical = path
        .canonicalize()
        .map_err(|err| XdevError::io(path, &err))?;
    if parent.is_some_and(|dir| canonical.parent() != Some(dir)) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("path escapes {context} directory: {}", path.display()),
        ));
    }
    Ok(canonical)
}

fn validate_archived_app(app: &Path) -> Result<(), XdevError> {
    let mut stack = vec![(app.to_path_buf(), 0_usize)];
    let mut remaining = BUNDLE_SCAN_ENTRIES_MAX;
    while let Some((dir, depth)) = stack.pop() {
        if depth > ARCHIVED_APP_DEPTH_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                "archived .app nesting too deep",
            ));
        }
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry in entries {
            remaining = remaining.checked_sub(1).ok_or_else(|| {
                XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    "too many entries in archived .app",
                )
            })?;
            let entry = entry.map_err(|err| XdevError::io(&dir, &err))?;
            let kind = entry
                .file_type()
                .map_err(|err| XdevError::io(&entry.path(), &err))?;
            if kind.is_dir() {
                stack.push((entry.path(), depth.saturating_add(1)));
            } else if kind.is_symlink() {
                let path = entry.path();
                if !is_safe_internal_symlink(app, &path)? {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "absolute, broken or escaping symlink in archived .app: {}",
                            path.display()
                        ),
                    ));
                }
            } else if !kind.is_file() {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "special file in archived .app",
                ));
            }
        }
    }
    Ok(())
}

fn is_test_plan(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "xctestrun") && path.is_file()
}

fn resolve_xctest_bundle(options: &TestOptions, env: &EnvSnapshot) -> Result<PathBuf, XdevError> {
    if let Some(explicit) = options
        .xctestrun
        .as_ref()
        .or(options.xctest_bundle.as_ref())
    {
        if !explicit.exists() {
            return Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("XCTest bundle does not exist: {}", explicit.display()),
            ));
        }
        return Ok(explicit.clone());
    }

    let build_root = resolve_build_root(&options.project_dir, env);
    let roots = [build_root, options.project_dir.clone()];
    for root in &roots {
        if let Some(found) = scan_for_xctest_bundle(root) {
            return Ok(found);
        }
    }

    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "no test plan or compiled test bundle found under {}",
            options.project_dir.display()
        ),
    )
    .with_hint("pass --xctestrun <plan> or --xctest-bundle <bundle or Swift Testing executable>"))
}

fn scan_for_xctest_bundle(dir: &Path) -> Option<PathBuf> {
    let mut remaining = BUNDLE_SCAN_ENTRIES_MAX;
    scan_test_products(dir, 0, &mut remaining)
}

fn scan_test_products(dir: &Path, depth: usize, remaining: &mut usize) -> Option<PathBuf> {
    if depth > BUNDLE_SCAN_DEPTH_MAX || *remaining == 0 || !dir.is_dir() {
        return None;
    }
    let mut paths: Vec<_> = fs::read_dir(dir)
        .ok()?
        .take(*remaining)
        .inspect(|_| *remaining = remaining.saturating_sub(1))
        .flatten()
        .filter(|entry| {
            !entry.file_name().to_string_lossy().starts_with('.')
                && entry.file_name() != "node_modules"
                && !entry.path().is_symlink()
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    if let Some(plan) = paths.iter().find(|path| is_test_plan(path)) {
        return Some(plan.clone());
    }
    paths.retain(|path| path.is_dir());
    for path in &paths {
        if path.extension().is_some_and(|ext| ext == "xctest")
            || (path.extension().is_some_and(|ext| ext == "app") && !test_plugins(path).is_empty())
        {
            return Some(path.clone());
        }
    }
    paths
        .iter()
        .find_map(|sub| scan_test_products(sub, depth + 1, remaining))
}

fn linux_test_plan(product: &Path, build_root: &Path) -> Result<PathBuf, XdevError> {
    if is_test_plan(product) {
        return Ok(product.to_path_buf());
    }
    let product_path = fs::canonicalize(product).map_err(|err| XdevError::io(product, &err))?;
    let mut plan = plist::Dictionary::new();
    if product_path.is_file() {
        add_test_target(&mut plan, &product_path, None)?;
    } else if product_path.extension().is_some_and(|ext| ext == "xctest") {
        let nested_host = product_path
            .parent()
            .filter(|p| p.ends_with("PlugIns"))
            .and_then(Path::parent)
            .filter(|p| p.extension().is_some_and(|ext| ext == "app"));
        let Some(host) = nested_host else {
            return Ok(product.to_path_buf());
        };
        add_test_target(&mut plan, host, Some(&product_path))?;
    } else if product_path.extension().is_some_and(|ext| ext == "app") {
        for plugin in test_plugins(&product_path) {
            add_test_target(&mut plan, &product_path, Some(&plugin))?;
        }
    }
    if plan.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "expected a test plan, .xctest, Swift Testing executable or .app with PlugIns/*.xctest",
        ));
    }
    let mut xml = Vec::new();
    Value::Dictionary(plan)
        .to_writer_xml(&mut xml)
        .map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("cannot encode test plan: {err}"),
            )
        })?;
    let root = SafeOutputRoot::open_or_create(build_root)?.open_subdir(Path::new("test-plans"))?;
    let dest = unique_path(root.path(), "plan").with_added_extension("xctestrun");
    root.write_if_changed(&dest, &xml)
}

fn add_test_target(
    plan: &mut plist::Dictionary,
    host: &Path,
    bundle: Option<&Path>,
) -> Result<(), XdevError> {
    let target = bundle
        .unwrap_or(host)
        .file_stem()
        .and_then(OsStr::to_str)
        .ok_or_else(|| XdevError::new(ErrorCode::InvalidArgument, "invalid test target name"))?;
    let mut fields = plist::Dictionary::new();
    fields.insert("TestHostPath".into(), host.display().to_string().into());
    if let Some(path) = bundle {
        fields.insert("TestBundlePath".into(), path.display().to_string().into());
        let ui = host
            .file_stem()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.ends_with("-Runner"))
            || target.ends_with("UITests");
        fields.insert("IsUITestBundle".into(), ui.into());
    } else {
        fields.insert("IsSwiftTesting".into(), true.into());
    }
    plan.insert(target.to_owned(), fields.into());
    Ok(())
}

fn test_plugins(app: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(app.join("PlugIns")) else {
        return Vec::new();
    };
    let mut plugins: Vec<_> = entries
        .take(BUNDLE_SCAN_ENTRIES_MAX)
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "xctest") && path.is_dir())
        .collect();
    plugins.sort();
    plugins
}

/// Reads `(app_name, bundle_identifier)` from a simulator `.app` bundle's `Info.plist`.
///
/// # Errors
///
/// Returns [`XdevError`] if `app_path` does not exist, is not a `.app` directory, or lacks
/// valid `Info.plist` bundle metadata.
pub fn read_sim_app_bundle_metadata(app_path: &Path) -> Result<(String, String), XdevError> {
    if !app_path.exists() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "simulator app bundle does not exist: {}",
                app_path.display()
            ),
        ));
    }
    if !app_path.is_dir() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "`simctl install` requires a `.app` bundle directory, got: {}",
                app_path.display()
            ),
        ));
    }
    let plist_path = app_path.join("Info.plist");
    let doc = Value::from_file(&plist_path).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed parsing {}: {err}", plist_path.display()),
        )
    })?;
    let dict = doc.as_dictionary().ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("{} is not a plist dictionary", plist_path.display()),
        )
    })?;
    let bundle_id = dict
        .get("CFBundleIdentifier")
        .and_then(Value::as_string)
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("{} missing CFBundleIdentifier", plist_path.display()),
            )
        })?
        .to_owned();
    let app_name = dict
        .get("CFBundleExecutable")
        .and_then(Value::as_string)
        .map(str::to_owned)
        .or_else(|| {
            app_path
                .file_stem()
                .and_then(OsStr::to_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "App".to_owned());
    Ok((app_name, bundle_id))
}

fn find_bundle_executable(bundle_path: &Path) -> Option<PathBuf> {
    if bundle_path.is_file() {
        return Some(bundle_path.to_path_buf());
    }
    let plist_path = bundle_path.join("Info.plist");
    if plist_path.is_file()
        && let Ok(val) = Value::from_file(&plist_path)
        && let Some(exec_name) = val
            .as_dictionary()
            .and_then(|d| d.get("CFBundleExecutable"))
            .and_then(Value::as_string)
    {
        for candidate in [
            bundle_path.join(exec_name),
            bundle_path.join("Contents").join("MacOS").join(exec_name),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(stem) = bundle_path.file_stem().and_then(OsStr::to_str) {
        for candidate in [
            bundle_path.join(stem),
            bundle_path.join("Contents").join("MacOS").join(stem),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn prepare_coverage_dir(
    project_dir: &Path,
    env: &EnvSnapshot,
) -> Result<(SafeOutputRoot, SafeOutputRoot, String), XdevError> {
    let build_root = resolve_build_root(project_dir, env);
    let root = SafeOutputRoot::open_or_create(&build_root)?;
    let coverage = root.open_subdir(Path::new("test-coverage"))?;
    let run_dir = unique_path(coverage.path(), "run");
    fs::create_dir(&run_dir).map_err(|err| XdevError::io(&run_dir, &err))?;
    let cov_root = coverage.open_subdir(&run_dir)?;
    let profraw_root = cov_root.open_subdir(Path::new("profraw"))?;
    let pattern = profraw_root
        .path()
        .join("xdev-%p.profraw")
        .to_string_lossy()
        .into_owned();
    Ok((cov_root, profraw_root, pattern))
}

fn unique_path(parent: &Path, name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{name}.{}.{seq}", std::process::id()))
}

fn prepare_test_outputs(product: &Path, options: &TestOptions) -> Result<(), XdevError> {
    let mut destinations = Vec::new();
    for path in [
        &options.junit_out,
        &options.lcov_out,
        &options.profdata_out,
        &options.result_bundle,
    ]
    .into_iter()
    .flatten()
    {
        let dest = artifact_destination(product, path)?;
        if destinations
            .iter()
            .any(|prior: &PathBuf| dest.starts_with(prior) || prior.starts_with(&dest))
        {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "overlapping test output paths",
            ));
        }
        destinations.push(dest);
    }
    if let Some(path) = &options.result_bundle {
        prepare_result_bundle(path)?;
    }
    for dest in destinations {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
        }
    }
    Ok(())
}

fn prepare_result_bundle(path: &Path) -> Result<(), XdevError> {
    if path.is_symlink()
        || (path.exists() && !fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none()))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "use a fresh result bundle directory",
        ));
    }
    Ok(())
}

// Keep a previous report intact until the runner has produced a replacement.
fn prepare_report(path: &mut Option<PathBuf>) -> Result<Option<StagedFile>, XdevError> {
    let Some(dest) = path else { return Ok(None) };
    if !dest.exists() && !dest.is_symlink() {
        return Ok(None);
    }
    let (stage, _) = StagedFile::create(dest)?;
    *dest = stage.path().to_path_buf();
    Ok(Some(stage))
}

fn finish_report(
    stage: Option<StagedFile>,
    dest: Option<&Path>,
) -> Result<Option<PathBuf>, XdevError> {
    let Some(dest) = dest else { return Ok(None) };
    let path = stage.as_ref().map_or(dest, StagedFile::path);
    if !path
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    {
        return Ok(None);
    }
    if let Some(stage) = stage {
        stage.publish(dest)?;
    }
    Ok(Some(dest.to_path_buf()))
}

fn read_test_summary(
    stdout: &str,
    combined: &str,
    options: &TestOptions,
    driver: SimctlDriverFlavor,
) -> Result<XctestRunSummary, XdevError> {
    if driver != SimctlDriverFlavor::Xcrun {
        if stdout.trim_start().starts_with('{') {
            return parse_xsim_xctest_json(stdout.as_bytes());
        }
        if let Some(dir) = &options.result_bundle {
            let path = dir.join("summary.json");
            if path.is_file() && !path.is_symlink() {
                let mut bytes = Vec::new();
                File::open(&path)
                    .and_then(|file| {
                        file.take(SIMCTL_JSON_BYTES_MAX as u64 + 1)
                            .read_to_end(&mut bytes)
                    })
                    .map_err(|err| XdevError::io(&path, &err))?;
                return parse_xsim_xctest_json(&bytes);
            }
        }
    }
    Ok(parse_xctest_output(combined))
}

impl XctestReport {
    fn complete(
        &mut self,
        options: &TestOptions,
        env: &EnvSnapshot,
        coverage: Option<(SafeOutputRoot, SafeOutputRoot, String)>,
    ) -> Result<(), XdevError> {
        for case in &mut self.summary.cases {
            case.name = redact_output(&case.name);
        }
        if self.summary.total == 0
            || self.raw_output.contains("__zero_events__")
            || self
                .summary
                .cases
                .iter()
                .any(|case| case.name.ends_with("__zero_events__"))
        {
            self.warnings.push("zero test events recorded".to_owned());
        }
        if options.result_bundle.is_some() && self.result_bundle.is_none() {
            self.warnings
                .push("runner did not write a result bundle".to_owned());
        }
        if self.junit_path.is_none() {
            self.junit_path = write_optional_junit(options, &self.xctest_bundle, &self.summary)?;
        }
        if let Some((root, profiles, _)) = coverage {
            self.profraw_files = collect_profraw_files(profiles.path())?;
            self.finalize_coverage(&root, options, env)?;
        }
        Ok(())
    }

    fn finalize_coverage(
        &mut self,
        root: &SafeOutputRoot,
        options: &TestOptions,
        env: &EnvSnapshot,
    ) -> Result<(), XdevError> {
        if self.profraw_files.is_empty() {
            let missing_lcov = self.lcov_path.is_none()
                && (options.lcov_out.is_some() || self.summary.coverage.is_none());
            if options.profdata_out.is_some() || missing_lcov {
                self.warnings.push(
                    "coverage requested, but no local `.profraw` profile files were emitted"
                        .to_owned(),
                );
            }
            return Ok(());
        }
        let dirs = search_dirs_with_swift(env);
        let Some(llvm_profdata) = find_executable_in_dirs(&dirs, "llvm-profdata") else {
            self.warnings
                .push("`llvm-profdata` missing, collected profiles without merging".to_owned());
            return Ok(());
        };
        let profile = options
            .profdata_out
            .clone()
            .unwrap_or_else(|| root.path().join("coverage.profdata"));
        run_llvm_profdata_merge(&llvm_profdata, &self.profraw_files, &profile)?;
        if let Some(dest) = &options.lcov_out
            && self.lcov_path.is_none()
        {
            let binary = test_plugins(&self.xctest_bundle)
                .iter()
                .find_map(|bundle| find_bundle_executable(bundle))
                .or_else(|| find_bundle_executable(&self.xctest_bundle));
            if let Some(llvm_cov) = find_executable_in_dirs(&dirs, "llvm-cov") {
                let target = binary.as_deref().unwrap_or(&self.xctest_bundle);
                let bytes = run_llvm_cov_lcov(&llvm_cov, &profile, target)?;
                write_file_atomic(dest, &bytes)?;
                self.lcov_path = Some(dest.clone());
            } else {
                self.warnings
                    .push("`llvm-cov` missing, skipped `--lcov-out` export".to_owned());
            }
        }
        self.profdata_path = Some(profile);
        Ok(())
    }
}

fn collect_profraw_files(dir: &Path) -> Result<Vec<PathBuf>, XdevError> {
    let mut set = BTreeSet::new();
    let entries = fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_file())
            && path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("profraw"))
        {
            set.insert(path);
        }
    }
    Ok(set.into_iter().collect())
}

fn run_llvm_profdata_merge(
    bin: &Path,
    profraws: &[PathBuf],
    output: &Path,
) -> Result<(), XdevError> {
    let mut cmd = Command::new(bin);
    cmd.args(["merge", "-sparse"]);
    for raw in profraws {
        cmd.arg(raw);
    }
    publish_report(output, |tmp, _file| {
        cmd.arg("-o").arg(tmp);
        run_llvm(&mut cmd, "llvm-profdata merge").map(drop)
    })
}

fn run_llvm_cov_lcov(bin: &Path, profdata: &Path, binary: &Path) -> Result<Vec<u8>, XdevError> {
    let mut cmd = Command::new(bin);
    cmd.arg("export")
        .arg("-format=lcov")
        .arg(format!("-instr-profile={}", profdata.display()))
        .arg(binary);
    run_llvm(&mut cmd, "llvm-cov export")
}

fn run_llvm(cmd: &mut Command, operation: &str) -> Result<Vec<u8>, XdevError> {
    let child = spawn_tool(cmd)?;
    let output = capture_tool(child, LCOV_BYTES_MAX, Path::new(cmd.get_program()))?;
    if !output.status.is_some_and(|status| status.success()) {
        let detail = redact_output(&String::from_utf8_lossy(&output.stderr));
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("`{operation}` failed: {}", detail.trim()),
        ));
    }
    Ok(output.stdout)
}

fn write_optional_junit(
    options: &TestOptions,
    bundle_path: &Path,
    summary: &XctestRunSummary,
) -> Result<Option<PathBuf>, XdevError> {
    let Some(junit_path) = &options.junit_out else {
        return Ok(None);
    };
    let suite_name = bundle_path
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or("XCTest");
    let xml = render_junit_xml(summary, suite_name);
    write_file_atomic(junit_path, xml.as_bytes())?;
    Ok(Some(junit_path.clone()))
}

fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), XdevError> {
    publish_report(dest, |path, file| {
        use std::io::Write as _;
        file.write_all(bytes)
            .map_err(|err| XdevError::io(path, &err))
    })
}

fn publish_report(
    dest: &Path,
    write: impl FnOnce(&Path, &mut File) -> Result<(), XdevError>,
) -> Result<(), XdevError> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
    let tmp = unique_path(parent, "report");
    let mut file = File::create_new(&tmp).map_err(|err| XdevError::io(&tmp, &err))?;
    write(&tmp, &mut file)
        .and_then(|()| {
            retry_interrupted(|| file.sync_all())
                .and_then(|()| fs::rename(&tmp, dest))
                .map_err(|err| XdevError::io(dest, &err))
        })
        .inspect_err(|_| {
            drop(fs::remove_file(&tmp));
        })
}

fn combine_runner_output(stdout: &str, stderr: &str) -> String {
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{}\n{}", stdout.trim_end(), stderr.trim_end()),
    }
}

fn simctl_cmd_error(op: &str, target: &str, out: &SimctlCommandOutput) -> XdevError {
    let code_num = out.exit_code;
    let detail = if !out.stderr.trim().is_empty() {
        out.stderr.trim()
    } else if !out.stdout.trim().is_empty() {
        out.stdout.trim()
    } else {
        "no diagnostic output"
    };
    let detail = redact_output(detail);
    let target = redact_output(target);
    let err_code = match out.exit_class {
        SimctlExitClass::Usage => ErrorCode::InvalidArgument,
        SimctlExitClass::InvalidDevice => ErrorCode::ProjectNotFound,
        _ => ErrorCode::IoError,
    };
    XdevError::new(
        err_code,
        format!("`simctl {op}` failed for `{target}` (exit {code_num}): {detail}"),
    )
}

fn search_dirs_from_env(env: &EnvSnapshot) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env
        .path
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(home) = &env.home {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join("Applications"));
    }
    dirs
}

fn search_dirs_with_swift(env: &EnvSnapshot) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(swift) = &env.xtoolbox_swift
        && let Some(parent) = swift.parent()
    {
        dirs.push(parent.to_path_buf());
    }
    dirs.extend(search_dirs_from_env(env));
    dirs
}

fn find_executable_in_dirs(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    for dir in dirs {
        let candidate = dir.join(name);
        if candidate
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        {
            return Some(candidate);
        }
    }
    None
}

/// Adds `port` to a comma- or space-separated port list unless it is already there.
///
/// Other entries stay as written, so that the simulator reports an invalid one.
fn with_host_port(ports: &str, port: u16) -> String {
    let ports = ports.trim();
    let listed = ports
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .any(|entry| entry.parse() == Ok(port));
    if listed {
        ports.to_owned()
    } else if ports.is_empty() {
        port.to_string()
    } else {
        format!("{ports},{port}")
    }
}

fn collect_xtoolbox_env(env: &EnvSnapshot) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let user_ports = env.xsim_allow_host_ports.as_deref().unwrap_or_default();
    map.insert(
        ENV_ALLOW_HOST_PORTS.to_owned(),
        with_host_port(user_ports, DEFAULT_METRO_PORT),
    );
    if let Some(home) = &env.xtoolbox_home {
        map.insert(
            "XTOOLBOX_HOME".to_owned(),
            home.to_string_lossy().into_owned(),
        );
    }
    if let Some(data_dir) = &env.xtoolbox_data_dir {
        map.insert(
            "XTOOLBOX_DATA_DIR".to_owned(),
            data_dir.to_string_lossy().into_owned(),
        );
    }
    if let Some(cache_dir) = &env.xtoolbox_cache_dir {
        map.insert(
            "XTOOLBOX_CACHE_DIR".to_owned(),
            cache_dir.to_string_lossy().into_owned(),
        );
    }
    map
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn test_products_preserve_host_paths_and_skip_generated_plans() {
        let dir = TempDir::new().unwrap();
        let build = dir.path().join(".xdev/build");
        let host = dir.path().join("Demo & App.app");
        let plugin = host.join("PlugIns/AppTests.xctest");
        fs::create_dir_all(&plugin).unwrap();
        for input in [&plugin, &host] {
            let path = linux_test_plan(input, &build).unwrap();
            assert!(path.starts_with(build.canonicalize().unwrap()));
            let doc = Value::from_file(path).unwrap();
            let target = doc.as_dictionary().unwrap()["AppTests"]
                .as_dictionary()
                .unwrap();
            assert_eq!(
                target["TestHostPath"].as_string(),
                host.canonicalize().unwrap().to_str()
            );
            assert_eq!(
                target["TestBundlePath"].as_string(),
                plugin.canonicalize().unwrap().to_str()
            );
            assert_eq!(target["IsUITestBundle"].as_boolean(), Some(false));
        }
        fs::create_dir(host.join("PlugIns/DemoUITests.xctest")).unwrap();
        let path = linux_test_plan(&host, &build).unwrap();
        let doc = Value::from_file(path).unwrap();
        let targets = doc.as_dictionary().unwrap();
        assert_eq!(targets.len(), 2);
        let ui = targets["DemoUITests"].as_dictionary().unwrap();
        assert_eq!(ui["IsUITestBundle"].as_boolean(), Some(true));
        assert_eq!(scan_for_xctest_bundle(&build), None);
        assert_eq!(scan_for_xctest_bundle(dir.path()), Some(host));
        let bare = build.join("Unit.xctest");
        fs::create_dir(&bare).unwrap();
        assert_eq!(linux_test_plan(&bare, &build).unwrap(), bare);
        let explicit = build.join("Product.xctestrun");
        fs::write(&explicit, b"fixture").unwrap();
        assert_eq!(scan_for_xctest_bundle(&build), Some(explicit.clone()));
        assert_eq!(linux_test_plan(&explicit, &build).unwrap(), explicit);
    }

    #[test]
    fn generated_plans_reject_symlink_escapes_and_stale_results() {
        let dir = TempDir::new().unwrap();
        let build = dir.path().join(".xdev/build");
        let outside = dir.path().join("node_modules");
        fs::create_dir_all(&build).unwrap();
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, build.join("test-plans")).unwrap();
        let swift = dir.path().join("SwiftSuite");
        fs::write(&swift, b"runner").unwrap();
        assert!(linux_test_plan(&swift, &build).is_err());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        let results = dir.path().join("old.xcresult");
        fs::create_dir(&results).unwrap();
        fs::write(results.join("summary.json"), b"old").unwrap();
        assert!(prepare_result_bundle(&results).is_err());
        let dest = dir.path().join("old.lcov");
        fs::write(&dest, b"previous").unwrap();
        let mut path = Some(dest.clone());
        let staged = prepare_report(&mut path).unwrap();
        assert_eq!(finish_report(staged, Some(&dest)).unwrap(), None);
        assert_eq!(fs::read(dest).unwrap(), b"previous");
    }

    #[test]
    fn xcarchive_rejects_linked_roots_products_and_non_directories() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let archive = dir.path().join("Demo.xcarchive");
        let linked = dir.path().join("Link.xcarchive");
        fs::create_dir_all(archive.join("Products/Applications")).unwrap();
        let app = archive.join("Products/Applications/Demo.app");
        fs::write(&app, b"wrong kind").unwrap();
        assert!(resolve_xcarchive(&archive).is_err());
        fs::remove_file(&app).unwrap();
        fs::create_dir_all(app.join("Frameworks")).unwrap();
        symlink("Frameworks", app.join("Internal")).unwrap();
        assert_eq!(
            resolve_xcarchive(&archive).unwrap(),
            app.canonicalize().unwrap()
        );
        symlink(&archive, &linked).unwrap();
        assert!(resolve_xcarchive(&linked).is_err());
        assert!(resolve_xcarchive(&linked.join("")).is_err());
        assert!(resolve_xcarchive(&linked.join(".")).is_err());
        fs::remove_file(&linked).unwrap();
        fs::create_dir(&linked).unwrap();
        symlink(archive.join("Products"), linked.join("Products")).unwrap();
        assert!(resolve_xcarchive(&linked).is_err());
        symlink("../../../../", app.join("Frameworks/Bad")).unwrap();
        assert!(resolve_xcarchive(&archive).is_err());
    }

    #[test]
    fn install_rejects_invalid_products_before_invoking_simctl() {
        let dir = TempDir::new().unwrap();
        let mut backend = SimctlBackend::for_macos_xcrun(dir.path().join("unused"));
        for name in ["Demo.ipa", "Demo.zip", "Demo.app", "Demo.txt"] {
            let path = dir.path().join(name);
            fs::write(&path, b"file").unwrap();
            assert_eq!(
                backend.install_app("U1", &path).unwrap_err().code(),
                ErrorCode::InvalidArgument
            );
        }
        backend.driver = SimctlDriverFlavor::Direct;
        for name in ["Demo.app", "Demo.txt"] {
            let path = dir.path().join(name);
            assert_eq!(
                backend.install_app("U1", &path).unwrap_err().code(),
                ErrorCode::InvalidArgument
            );
        }
        assert_eq!(
            backend.install_app("U1", dir.path()).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn tool_spawn_retries_busy_executables_and_interrupts_only() {
        let mut events = [
            ErrorKind::ExecutableFileBusy,
            ErrorKind::Interrupted,
            ErrorKind::PermissionDenied,
        ]
        .into_iter();
        let err =
            spawn_with_retry(|| events.next().map_or(Ok(()), |kind| Err(kind.into()))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(events.next(), None);
    }

    #[test]
    fn coverage_runs_keep_separate_profiles_and_failed_reports_preserve_previous_data() {
        let dir = TempDir::new().unwrap();
        let env = EnvSnapshot::default();
        let (_, first, _) = prepare_coverage_dir(dir.path(), &env).unwrap();
        let marker = first.path().join("run.profraw");
        fs::write(&marker, b"first").unwrap();
        let (_, second, _) = prepare_coverage_dir(dir.path(), &env).unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(
            collect_profraw_files(second.path()).unwrap(),
            [] as [PathBuf; 0]
        );
        assert_eq!(fs::read(&marker).unwrap(), b"first");
        let report = dir.path().join("out.profdata");
        fs::write(&report, b"previous").unwrap();
        let result = publish_report(&report, |_, _| {
            Err(XdevError::new(ErrorCode::IoError, "failed"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(report).unwrap(), b"previous");
    }

    #[test]
    fn log_capture_bounds_unterminated_lines_and_reaps_on_timeout() {
        let dir = TempDir::new().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(dir.path())
            .args(["-c", "printf 'line\\n'; /bin/sleep 10 & wait"]);
        let child = spawn_tool(&mut cmd).unwrap();
        let start = Instant::now();
        let report = collect_streamed_logs(child, "test", 5, Duration::from_millis(300)).unwrap();
        assert!(report.timed_out);
        assert!(start.elapsed() < Duration::from_secs(4));
        assert_eq!(report.lines, ["line"]);

        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(dir.path())
            .args(["-c", "printf 'unterminated'; /bin/sleep 10"]);
        let child = spawn_tool(&mut cmd).unwrap();
        let capture = capture_pipes(child, 4, Some(1), Duration::from_secs(2)).unwrap();
        assert!(capture.truncated);
        assert!(!capture.timed_out);
        assert_eq!(capture.stdout, b"unte");
    }

    #[test]
    fn plans_macos_xcrun_and_xtoolbox_simctl_arguments() {
        let xcrun = SimctlBackend::for_macos_xcrun(PathBuf::from("/usr/bin/xcrun"));
        assert_eq!(
            xcrun.plan_args(&args_boot("BOOT-UDID")),
            vec!["simctl", "boot", "BOOT-UDID"]
        );
        assert_eq!(
            xcrun.plan_log_stream_args(
                "booted",
                Some("process == \"App\""),
                Some("compact"),
                Some(5)
            ),
            vec![
                "simctl",
                "spawn",
                "booted",
                "log",
                "stream",
                "--predicate",
                "process == \"App\"",
                "--style",
                "compact",
            ]
        );

        let xtb = SimctlBackend {
            program: PathBuf::from("/usr/local/bin/xtoolbox"),
            base_args: vec!["simctl".to_owned()],
            driver: SimctlDriverFlavor::Xtoolbox,
            env_overrides: BTreeMap::new(),
        };
        assert_eq!(
            xtb.plan_log_stream_args("booted", Some("SpringBoard"), None, Some(3)),
            vec![
                "simctl",
                "log",
                "booted",
                "stream",
                "--predicate",
                "SpringBoard",
                "--timeout",
                "3",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovers_xtoolbox_simctl_override_before_path_fallback() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let override_simctl = dir.path().join("custom-simctl");
        let path_xtoolbox = dir.path().join("xtoolbox");
        for bin in [&override_simctl, &path_xtoolbox] {
            fs::write(bin, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let env_override = EnvSnapshot {
            path: dir.path().display().to_string(),
            xtoolbox_simctl: Some(override_simctl.clone()),
            ..EnvSnapshot::default()
        };
        let b1 = SimctlBackend::discover(HostPlatform::Linux, &env_override).unwrap();
        assert_eq!(b1.program, override_simctl);
        assert_eq!(b1.driver, SimctlDriverFlavor::Direct);
        assert_eq!(b1.base_args, Vec::<String>::new());

        let env_xtb = EnvSnapshot {
            path: dir.path().display().to_string(),
            ..EnvSnapshot::default()
        };
        let b2 = SimctlBackend::discover(HostPlatform::Linux, &env_xtb).unwrap();
        assert_eq!(b2.program, path_xtoolbox);
        assert_eq!(b2.driver, SimctlDriverFlavor::Xtoolbox);
        assert_eq!(b2.base_args, vec!["simctl"]);

        // Explicit XTOOLBOX_SIMCTL pointing at `xtoolbox` preserves `simctl` subcommand flavor.
        let env_explicit_xtb = EnvSnapshot {
            xtoolbox_simctl: Some(path_xtoolbox.clone()),
            ..EnvSnapshot::default()
        };
        let b3 = SimctlBackend::discover(HostPlatform::Linux, &env_explicit_xtb).unwrap();
        assert_eq!(b3.program, path_xtoolbox);
        assert_eq!(b3.driver, SimctlDriverFlavor::Xtoolbox);
        assert_eq!(b3.base_args, vec!["simctl"]);
    }

    #[test]
    fn host_port_list_keeps_user_entries_and_adds_each_port_once() {
        for (ports, port, expected) in [
            ("", 8081, "8081"),
            ("  ", 8081, "8081"),
            ("8081", 8081, "8081"),
            ("3000 8081", 8081, "3000 8081"),
            ("3000", 8081, "3000,8081"),
            ("18081", 8081, "18081,8081"),
            ("nope,0", 8081, "nope,0,8081"),
        ] {
            assert_eq!(with_host_port(ports, port), expected, "{ports:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn boot_passes_metro_and_user_ports_to_linux_simulators_only() {
        let dir = TempDir::new().unwrap();
        let simctl = dir.path().join("simctl");
        fs::write(
            &simctl,
            "#!/bin/sh\nprintf '%s' \"$XSIM_ALLOW_HOST_PORTS\" > \"$0.$1\"\n",
        )
        .unwrap();
        crate::test_support::make_executable(&simctl).unwrap();
        let env = EnvSnapshot {
            xtoolbox_simctl: Some(simctl),
            xsim_allow_host_ports: Some("3000".to_owned()),
            ..EnvSnapshot::default()
        };
        let mut backend = SimctlBackend::discover(HostPlatform::Linux, &env).unwrap();
        backend.allow_host_port(8090);
        backend.boot_if_needed("SIM-1").unwrap();
        for command in ["boot", "bootstatus"] {
            assert_eq!(
                fs::read_to_string(dir.path().join(format!("simctl.{command}"))).unwrap(),
                "3000,8081,8090"
            );
        }

        let mut xcrun = SimctlBackend::for_macos_xcrun(PathBuf::from("/usr/bin/xcrun"));
        xcrun.allow_host_port(8090);
        assert!(xcrun.env_overrides.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn stream_logs_applies_drain_slack_for_flushing_logs() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let flush_bin = dir.path().join("simctl-flush");
        fs::write(
            &flush_bin,
            "#!/bin/sh\nsleep 1.1\nprintf 'flushed-line\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&flush_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let flush_backend = SimctlBackend::discover(
            HostPlatform::Linux,
            &EnvSnapshot {
                xtoolbox_simctl: Some(flush_bin),
                ..EnvSnapshot::default()
            },
        )
        .unwrap();
        let mut flush_err = Vec::new();
        let flush_report = flush_backend
            .stream_logs_with_stderr("SIM-1", None, None, 1, 20, Some(&mut flush_err))
            .unwrap();
        assert!(!flush_report.timed_out);
        assert!(!flush_report.truncated);
        assert_eq!(flush_report.lines, vec!["flushed-line"]);
        assert_eq!(flush_err, [] as [u8; 0]);
    }

    #[cfg(unix)]
    #[test]
    fn stream_logs_warns_on_timeout_and_truncation() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let slow_bin = dir.path().join("simctl-slow");
        fs::write(
            &slow_bin,
            "#!/bin/sh\nprintf 'first\\n'\n/bin/sleep 5 & wait\n",
        )
        .unwrap();
        fs::set_permissions(&slow_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let slow_backend = SimctlBackend::discover(
            HostPlatform::Linux,
            &EnvSnapshot {
                xtoolbox_simctl: Some(slow_bin),
                ..EnvSnapshot::default()
            },
        )
        .unwrap();
        let mut slow_err = Vec::new();
        let slow_report = slow_backend
            .stream_logs_with_budget(
                "SIM-1",
                None,
                None,
                LogStreamBudget {
                    timeout_secs: 1,
                    max_lines: 20,
                    drain_slack: Duration::from_millis(50),
                },
                Some(&mut slow_err),
            )
            .unwrap();
        assert!(slow_report.timed_out);
        let slow_msg = String::from_utf8(slow_err).unwrap();
        assert!(slow_msg.contains("warning:"), "{slow_msg}");
        assert!(slow_msg.contains("timed out"), "{slow_msg}");

        let noisy_bin = dir.path().join("simctl-noisy");
        fs::write(&noisy_bin, "#!/bin/sh\nprintf 'a\\nb\\nc\\nd\\ne\\n'\n").unwrap();
        fs::set_permissions(&noisy_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let noisy_backend = SimctlBackend::discover(
            HostPlatform::Linux,
            &EnvSnapshot {
                xtoolbox_simctl: Some(noisy_bin),
                ..EnvSnapshot::default()
            },
        )
        .unwrap();
        let mut noisy_err = Vec::new();
        let noisy_report = noisy_backend
            .stream_logs_with_stderr("SIM-1", None, None, 1, 2, Some(&mut noisy_err))
            .unwrap();
        assert!(noisy_report.truncated);
        assert_eq!(noisy_report.lines.len(), 2);
        let noisy_msg = String::from_utf8(noisy_err).unwrap();
        assert!(noisy_msg.contains("warning:"), "{noisy_msg}");
        assert!(noisy_msg.contains("truncated"), "{noisy_msg}");
    }
}
