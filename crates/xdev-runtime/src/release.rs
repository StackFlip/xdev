//! Release `.ipa` build/upload handoff, sharded `XCTest`/`XCUITest` execution with `LCOV`
//! coverage merging, and `ureq` + `rustix` `flock` remote binary cache client.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, flock};
use xdev_core::cli::XDEV_VERSION;
use xdev_core::detect::detect_project;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BuildCachePolicy, BuildConfiguration, BundlerPolicy, DeviceSelector, HostPlatform,
    InstallPolicy, NetworkMode, OutputFormat, ProjectKind, RebundlePolicy, RunIosOptions,
};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::release::{
    CoverageSummary, ExportMethod, IpaPackageReport, LcovRecord, REMOTE_CACHE_BYTES_MAX,
    RedactedCacheToken, ReleaseBuildOptions, ReleaseValidationReport, RemoteCacheConfig,
    RemoteCacheKey, RemoteCacheManifest, ShardStrategy, TestCaseSpec, TestShard, emit_lcov,
    enforce_min_coverage, merge_lcov_reports, package_app_to_ipa, parse_lcov, plan_test_shards,
    sha256_file_streaming, summarize_lcov, validate_release_ipa,
};

use crate::bare_rn::run_linux_bare_rn_build;
use crate::build_common::{copy_app_bundle_to, resolve_build_root, resolve_shared_cache_dir};
use crate::expo_build::run_linux_expo_build;
use crate::nitro_ui::run_linux_nitro_ui_build;
use crate::toolchain::{EnvSnapshot, ToolchainProbe};

/// Maximum number of concurrent test shards accepted by [`run_sharded_tests`].
pub const TEST_SHARDS_MAX: usize = 32;

const PROFILE_BYTES_MAX: u64 = 4 * 1024 * 1024;
const MANIFEST_JSON_BYTES_MAX: u64 = 1024 * 1024;
const STREAM_BUF_BYTES: usize = 64 * 1024;

/// Explicit release, remote cache, and `RPC` environment settings captured once at process entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteCacheEnv {
    /// Optional `XDEV_REMOTE_CACHE_URL` base endpoint (`https://` or loopback `http://127.0.0.1`).
    pub remote_cache_url: Option<String>,
    /// Optional redacted `XDEV_REMOTE_CACHE_TOKEN` bearer token (never serialized or logged).
    pub remote_cache_token: Option<RedactedCacheToken>,
    /// Optional explicit `XTOOLBOX_BIN` executable override for `xtoolbox upload`.
    pub xtoolbox_bin: Option<PathBuf>,
    /// Optional `XDEV_RPC_SOCKET` UNIX domain socket path override.
    pub xdev_rpc_socket: Option<PathBuf>,
}

/// Execution mode recorded in [`ReleaseBuildReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseBuildMode {
    /// `--dry-run` planned inputs without packaging or uploading.
    DryRun,
    /// Packaged `.app` into `.ipa` on disk.
    Packaged,
}

/// Structured report returned by [`run_release_build`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReleaseBuildReport {
    /// App target name.
    pub app_name: String,
    /// App bundle identifier when discovered.
    pub bundle_identifier: Option<String>,
    /// Build configuration (`Debug` or `Release`).
    pub configuration: BuildConfiguration,
    /// Distribution export method (`app-store`, `ad-hoc`, `development`).
    pub export_method: ExportMethod,
    /// Source `.app` bundle path (or planned directory during `--dry-run`).
    pub app_bundle_path: PathBuf,
    /// Target `.ipa` output path.
    pub ipa_path: PathBuf,
    /// Lowercase `SHA-256` hex digest of the packaged `.ipa`, when written.
    pub ipa_sha256: Option<String>,
    /// Packaged `.ipa` size in bytes, when written.
    pub archive_bytes: Option<u64>,
    /// Execution mode (`dry_run` or `packaged`).
    pub mode: ReleaseBuildMode,
    /// `true` when offline App Store `.ipa` validation succeeded.
    pub validated: bool,
    /// `true` when `xtoolbox upload <ipa>` succeeded.
    pub uploaded: bool,
    /// Detailed offline `.ipa` validation report, when run.
    pub validation: Option<ReleaseValidationReport>,
}

/// Executes `xdev build`: compiles or consumes `--app-bundle`, embeds `--profile`, packages `.ipa`,
/// validates offline via [`validate_release_ipa`], and optionally hands off to `xtoolbox upload`.
///
/// # Errors
///
/// Returns [`XdevError`] when project build, `.ipa` packaging, offline App Store validation, or
/// `xtoolbox upload` fails.
pub fn run_release_build(
    options: &ReleaseBuildOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
) -> Result<ReleaseBuildReport, XdevError> {
    let build_root = resolve_build_root(&options.project_dir, env);
    if options.dry_run {
        return plan_dry_run_release_build(options, probe.host, &build_root);
    }

    let (app_name, bundle_id, built_app) = resolve_or_build_app_bundle(options, probe, env)?;
    let (bundle_to_pack, _stage_guard) = prepare_bundle_with_profile(
        &built_app,
        options.provisioning_profile.as_deref(),
        &build_root,
    )?;

    let ipa_path = options
        .output
        .clone()
        .unwrap_or_else(|| build_root.join("release").join(format!("{app_name}.ipa")));
    let pkg: IpaPackageReport = package_app_to_ipa(&bundle_to_pack, &ipa_path)?;

    let validation = if options.no_verify {
        None
    } else {
        let require_signed = options.export_method == ExportMethod::AppStore
            && options.configuration == BuildConfiguration::Release;
        Some(validate_release_ipa(
            &ipa_path,
            options.export_method,
            require_signed,
        )?)
    };

    if options.upload {
        invoke_xtoolbox_upload(&ipa_path, env, remote_env)?;
    }

    let resolved_bundle_id = validation
        .as_ref()
        .map(|v| v.bundle_identifier.clone())
        .or(bundle_id);
    Ok(ReleaseBuildReport {
        app_name,
        bundle_identifier: resolved_bundle_id,
        configuration: options.configuration,
        export_method: options.export_method,
        app_bundle_path: built_app,
        ipa_path: pkg.ipa_path,
        ipa_sha256: Some(pkg.sha256),
        archive_bytes: Some(pkg.archive_bytes),
        mode: ReleaseBuildMode::Packaged,
        validated: validation.is_some(),
        uploaded: options.upload,
        validation,
    })
}

fn plan_dry_run_release_build(
    options: &ReleaseBuildOptions,
    host: HostPlatform,
    build_root: &Path,
) -> Result<ReleaseBuildReport, XdevError> {
    if let Some(profile) = &options.provisioning_profile
        && !profile.is_file()
    {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("provisioning profile not found: {}", profile.display()),
        ));
    }
    let (app_name, app_bundle_path) = if let Some(bundle) = &options.app_bundle {
        if !bundle.is_dir() {
            return Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("--app-bundle directory not found: {}", bundle.display()),
            ));
        }
        let stem = bundle
            .file_stem()
            .map_or_else(|| "App".to_owned(), |s| s.to_string_lossy().into_owned());
        (stem, bundle.clone())
    } else {
        let summary = detect_project(&options.project_dir, host)?;
        let stem = summary.package_name.unwrap_or_else(|| "App".to_owned());
        (
            stem.clone(),
            build_root.join("release").join(format!("{stem}.app")),
        )
    };
    let ipa_path = options
        .output
        .clone()
        .unwrap_or_else(|| build_root.join("release").join(format!("{app_name}.ipa")));
    Ok(ReleaseBuildReport {
        app_name,
        bundle_identifier: None,
        configuration: options.configuration,
        export_method: options.export_method,
        app_bundle_path,
        ipa_path,
        ipa_sha256: None,
        archive_bytes: None,
        mode: ReleaseBuildMode::DryRun,
        validated: false,
        uploaded: false,
        validation: None,
    })
}

fn resolve_or_build_app_bundle(
    options: &ReleaseBuildOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(String, Option<String>, PathBuf), XdevError> {
    if let Some(bundle) = &options.app_bundle {
        if !bundle.is_dir() {
            return Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("--app-bundle directory not found: {}", bundle.display()),
            ));
        }
        let stem = bundle
            .file_stem()
            .map_or_else(|| "App".to_owned(), |s| s.to_string_lossy().into_owned());
        return Ok((stem, None, bundle.clone()));
    }

    let summary = detect_project(&options.project_dir, probe.host)?;
    if probe.host != HostPlatform::Linux {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "on non-Linux hosts pass --app-bundle <path.app> produced by Xcode",
        ));
    }
    let run_opts = RunIosOptions {
        project_dir: options.project_dir.clone(),
        configuration: options.configuration,
        device: DeviceSelector::GenericBuildOnly,
        port: xdev_core::model::DEFAULT_METRO_PORT,
        scheme: None,
        binary: None,
        output: None,
        dev_client_ipa: None,
        build_cache: BuildCachePolicy::Reuse,
        install: InstallPolicy::SkipInstall,
        bundler: BundlerPolicy::Skip,
        rebundle: RebundlePolicy::Default,
        simulator: false,
        sim_os: None,
        sim_arch: None,
        output_format: OutputFormat::Json,
    };
    dispatch_linux_release_build(summary.kind, &run_opts, probe, env)
}

fn dispatch_linux_release_build(
    kind: ProjectKind,
    run_opts: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(String, Option<String>, PathBuf), XdevError> {
    match kind {
        ProjectKind::Expo => {
            let rep = run_linux_expo_build(run_opts, probe, env)?;
            Ok((
                rep.app_name,
                Some(rep.bundle_identifier),
                rep.app_bundle_path,
            ))
        }
        ProjectKind::BareReactNative => {
            let rep = run_linux_bare_rn_build(run_opts, probe, env)?;
            Ok((
                rep.app_name,
                Some(rep.bundle_identifier),
                rep.app_bundle_path,
            ))
        }
        ProjectKind::NitroUi => {
            let rep = run_linux_nitro_ui_build(run_opts, probe, env)?;
            Ok((
                rep.app_name,
                Some(rep.bundle_identifier),
                rep.app_bundle_path,
            ))
        }
        ProjectKind::XcodeProject
        | ProjectKind::Flutter
        | ProjectKind::KotlinMultiplatform
        | ProjectKind::RustIos
        | ProjectKind::DotnetIos => run_ecosystem_release_build(kind, run_opts, probe, env),
        ProjectKind::SwiftPackage => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "pass --app-bundle <path.app> when packaging a standalone SwiftPackage release IPA",
        )),
    }
}

fn run_ecosystem_release_build(
    kind: ProjectKind,
    run_opts: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(String, Option<String>, PathBuf), XdevError> {
    let rep = match kind {
        ProjectKind::XcodeProject => {
            crate::ecosystem::run_linux_xcode_project_build(run_opts, probe, env, None)?
        }
        ProjectKind::Flutter => {
            crate::ecosystem::run_linux_flutter_build(run_opts, probe, env, None)?
        }
        ProjectKind::KotlinMultiplatform => {
            crate::ecosystem::run_linux_kmp_build(run_opts, probe, env, None)?
        }
        ProjectKind::RustIos => {
            crate::ecosystem::run_linux_rust_ios_build(run_opts, probe, env, None)?
        }
        ProjectKind::DotnetIos => {
            crate::ecosystem::run_linux_dotnet_ios_build(run_opts, probe, env, None)?
        }
        _ => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("unsupported ecosystem release kind: {kind:?}"),
            ));
        }
    };
    Ok((rep.app_name, rep.bundle_identifier, rep.artifact_path))
}

struct StageCleanup {
    dir: Option<PathBuf>,
}

impl Drop for StageCleanup {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir
            && dir.exists()
        {
            let _ = fs::remove_dir_all(dir).ok();
        }
    }
}

fn prepare_bundle_with_profile(
    src_app: &Path,
    profile_opt: Option<&Path>,
    build_root: &Path,
) -> Result<(PathBuf, StageCleanup), XdevError> {
    let Some(profile_path) = profile_opt else {
        return Ok((src_app.to_path_buf(), StageCleanup { dir: None }));
    };
    if !profile_path.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("provisioning profile not found: {}", profile_path.display()),
        ));
    }
    let meta = fs::metadata(profile_path).map_err(|err| XdevError::io(profile_path, &err))?;
    if meta.len() == 0 || meta.len() > PROFILE_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "provisioning profile size invalid: {}",
                profile_path.display()
            ),
        ));
    }
    let stage_parent = build_root.join(format!("release-stage.{}", std::process::id()));
    let safe_stage = SafeOutputRoot::open_or_create(&stage_parent)?;
    let app_name = src_app.file_name().map_or_else(
        || "App.app".to_owned(),
        |s| s.to_string_lossy().into_owned(),
    );
    let staged_app = safe_stage.path().join(&app_name);
    copy_app_bundle_to(src_app, &staged_app)?;
    let profile_bytes = fs::read(profile_path).map_err(|err| XdevError::io(profile_path, &err))?;
    safe_stage.write_if_changed(&staged_app.join("embedded.mobileprovision"), &profile_bytes)?;
    Ok((
        staged_app,
        StageCleanup {
            dir: Some(stage_parent),
        },
    ))
}

/// Resolves the `xtoolbox` executable from `XTOOLBOX_BIN`, `PATH`, or `HOME` standard locations.
#[must_use]
pub fn resolve_xtoolbox_bin(env: &EnvSnapshot, remote_env: &RemoteCacheEnv) -> Option<PathBuf> {
    if let Some(explicit) = &remote_env.xtoolbox_bin
        && explicit.is_file()
    {
        return Some(explicit.clone());
    }
    for dir in env.path.split(':').filter(|s| !s.is_empty()) {
        let candidate = Path::new(dir).join("xtoolbox");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(home) = &env.home {
        for rel in [".local/bin/xtoolbox", "Applications/xtoolbox"] {
            let candidate = home.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn invoke_xtoolbox_upload(
    ipa_path: &Path,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
) -> Result<(), XdevError> {
    let xtoolbox_bin = resolve_xtoolbox_bin(env, remote_env).ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "xtoolbox executable not found for --upload",
        )
        .with_hint("install xtoolbox or set XTOOLBOX_BIN=/path/to/xtoolbox")
    })?;
    let mut cmd = Command::new(&xtoolbox_bin);
    cmd.arg("upload").arg(ipa_path).stdin(Stdio::null());
    if let Some(home) = &env.xtoolbox_home {
        cmd.env("XTOOLBOX_HOME", home);
    }
    if let Some(data_dir) = &env.xtoolbox_data_dir {
        cmd.env("XTOOLBOX_DATA_DIR", data_dir);
    }
    if let Some(cache_dir) = &env.xtoolbox_cache_dir {
        cmd.env("XTOOLBOX_CACHE_DIR", cache_dir);
    }
    let output = cmd.output().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed running {} upload: {err}", xtoolbox_bin.display()),
        )
    })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "xtoolbox upload failed (status {}): {}",
                output.status.code().unwrap_or(1),
                detail.trim()
            ),
        ));
    }
    Ok(())
}

/// Output captured from running a single `XCTest` / `XCUITest` shard.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ShardRunOutput {
    /// Zero-based shard index.
    pub shard_index: usize,
    /// Target device or simulator identifier.
    pub device_id: String,
    /// Whether every test in the shard passed.
    pub passed: bool,
    /// Optional raw `LCOV` coverage trace emitted by this shard.
    pub lcov_raw: Option<String>,
    /// Elapsed wall-clock execution duration in milliseconds.
    pub duration_ms: u64,
    /// Concise status summary.
    pub summary: String,
}

/// Pluggable execution backend for running a single [`TestShard`].
pub trait ShardCommandRunner: Sync {
    /// Runs `shard` against its assigned target device and returns [`ShardRunOutput`].
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when spawning or collecting the shard test runner fails.
    fn run_shard(&self, shard: &TestShard) -> Result<ShardRunOutput, XdevError>;
}

/// `simctl`-backed [`ShardCommandRunner`] for running `XCTest`/`XCUITest` commands across simulators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimctlShardRunner {
    /// Resolved `simctl` (or `xcrun`) executable path.
    pub simctl_bin: PathBuf,
    /// Target iOS bundle identifier under test.
    pub bundle_identifier: String,
    /// Optional path pattern or directory where shards write `.lcov` output.
    pub coverage_dir: Option<PathBuf>,
}

impl ShardCommandRunner for SimctlShardRunner {
    fn run_shard(&self, shard: &TestShard) -> Result<ShardRunOutput, XdevError> {
        let started = Instant::now();
        let test_list = shard
            .tests
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<&str>>()
            .join(",");
        let out = Command::new(&self.simctl_bin)
            .args(["spawn", &shard.device_id, "xctest", &self.bundle_identifier])
            .env("XDEV_SHARD_INDEX", shard.shard_index.to_string())
            .env("XDEV_SHARD_TOTAL", shard.total_shards.to_string())
            .env("XDEV_SHARD_TESTS", &test_list)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| {
                XdevError::new(
                    ErrorCode::IoError,
                    format!("failed running {} shard: {err}", self.simctl_bin.display()),
                )
            })?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let lcov_raw = self.read_shard_lcov(shard.shard_index)?;
        let passed = out.status.success();
        let summary = if passed {
            format!(
                "shard {} passed ({} tests)",
                shard.shard_index,
                shard.tests.len()
            )
        } else {
            format!(
                "shard {} failed (exit {}): {}",
                shard.shard_index,
                out.status.code().unwrap_or(1),
                String::from_utf8_lossy(&out.stderr).trim()
            )
        };
        Ok(ShardRunOutput {
            shard_index: shard.shard_index,
            device_id: shard.device_id.clone(),
            passed,
            lcov_raw,
            duration_ms,
            summary,
        })
    }
}

impl SimctlShardRunner {
    fn read_shard_lcov(&self, shard_index: usize) -> Result<Option<String>, XdevError> {
        let Some(dir) = &self.coverage_dir else {
            return Ok(None);
        };
        let path = dir.join(format!("shard-{shard_index}.lcov"));
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path).map_err(|err| XdevError::io(&path, &err))?;
        Ok(Some(text))
    }
}

/// Parameters for [`run_sharded_tests`].
#[derive(Debug, Clone, PartialEq)]
pub struct ShardedTestRequest {
    /// Target devices or simulators forming the pool (`1..=TEST_SHARDS_MAX`).
    pub devices: Vec<String>,
    /// Complete list of test cases to partition across `devices`.
    pub tests: Vec<TestCaseSpec>,
    /// Partitioning strategy (`RoundRobin` or `DurationBalanced`).
    pub strategy: ShardStrategy,
    /// Optional minimum `LCOV` line coverage percentage gate (`0.0..=100.0`).
    pub min_coverage_pct: Option<f64>,
    /// Optional destination path where merged canonical `LCOV` is written atomically.
    pub merged_lcov_output: Option<PathBuf>,
}

/// Complete report emitted by [`run_sharded_tests`].
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ShardedTestReport {
    /// Planned deterministic test shards.
    pub shards: Vec<TestShard>,
    /// Per-shard execution results ordered by `shard_index`.
    pub results: Vec<ShardRunOutput>,
    /// Merged `LCOV` coverage summary across all shards.
    pub coverage: CoverageSummary,
    /// Path where merged `LCOV` was written, if configured.
    pub merged_lcov_path: Option<PathBuf>,
    /// `true` when every shard passed.
    pub all_passed: bool,
}

/// Partitions tests across `request.devices`, runs shards concurrently via `runner`, merges
/// `LCOV` coverage reports, writes the merged tracefile atomically, and enforces `--min-coverage`.
///
/// # Errors
///
/// Returns [`XdevError`] if shard count exceeds [`TEST_SHARDS_MAX`], planning fails, any shard
/// fails execution, `LCOV` parsing fails, or coverage falls below `min_coverage_pct`.
pub fn run_sharded_tests(
    request: &ShardedTestRequest,
    runner: &dyn ShardCommandRunner,
) -> Result<ShardedTestReport, XdevError> {
    if request.devices.len() > TEST_SHARDS_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("device pool exceeds {TEST_SHARDS_MAX} shards"),
        ));
    }
    let shards = plan_test_shards(&request.devices, &request.tests, request.strategy)?;
    let results = execute_shards_scoped(&shards, runner)?;

    let mut parsed_lcovs: Vec<Vec<LcovRecord>> = Vec::new();
    for res in &results {
        if let Some(raw) = &res.lcov_raw {
            parsed_lcovs.push(parse_lcov(raw)?);
        }
    }
    let merged = merge_lcov_reports(&parsed_lcovs);
    let coverage = summarize_lcov(&merged);
    if let Some(dest) = &request.merged_lcov_output {
        let rendered = emit_lcov(&merged);
        write_atomic_bytes(dest, rendered.as_bytes())?;
    }

    let all_passed = results.iter().all(|r| r.passed);
    if !all_passed {
        let failed: Vec<String> = results
            .iter()
            .filter(|r| !r.passed)
            .map(|r| format!("{} ({})", r.device_id, r.summary))
            .collect();
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("sharded tests failed: {}", failed.join("; ")),
        ));
    }
    if let Some(min_cov) = request.min_coverage_pct {
        enforce_min_coverage(&coverage, min_cov)?;
    }

    Ok(ShardedTestReport {
        shards,
        results,
        coverage,
        merged_lcov_path: request.merged_lcov_output.clone(),
        all_passed,
    })
}

fn execute_shards_scoped(
    shards: &[TestShard],
    runner: &dyn ShardCommandRunner,
) -> Result<Vec<ShardRunOutput>, XdevError> {
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(shards.len());
        for shard in shards {
            handles.push(scope.spawn(move || runner.run_shard(shard)));
        }
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            let res = handle.join().map_err(|_| {
                XdevError::new(
                    ErrorCode::IoError,
                    "test shard worker thread terminated unexpectedly",
                )
            })??;
            out.push(res);
        }
        out.sort_by_key(|r| r.shard_index);
        Ok(out)
    })
}

struct FlockGuard {
    file: File,
}

impl FlockGuard {
    fn acquire(lock_path: &Path) -> Result<Self, XdevError> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path)
            .map_err(|err| XdevError::io(lock_path, &err))?;
        flock(&file, FlockOperation::LockExclusive).map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed acquiring cache lock {}: {err}", lock_path.display()),
            )
        })?;
        Ok(Self { file })
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock).ok();
    }
}

/// Non-secret status report emitted by [`RemoteBinaryCacheClient::status`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteCacheStatusReport {
    /// Whether a remote binary cache URL is configured.
    pub configured: bool,
    /// Configured base URL without any credentials.
    pub base_url: Option<String>,
    /// `true` when `XDEV_REMOTE_CACHE_TOKEN` is configured (value never logged).
    pub has_auth_token: bool,
    /// Network reachability mode (`online` or `offline`).
    pub network_mode: NetworkMode,
    /// Local disk cache root directory.
    pub local_cache_dir: PathBuf,
    /// Whether the queried [`RemoteCacheKey`] already exists locally and verifies cleanly.
    pub local_hit: bool,
}

/// Result returned by [`RemoteBinaryCacheClient::pull`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteCachePullReport {
    /// Queried cache key.
    pub key: RemoteCacheKey,
    /// `true` when a verified archive was placed at `output_path`.
    pub hit: bool,
    /// `true` when `--offline` skipped remote HTTP lookup.
    pub offline_bypassed: bool,
    /// Verified lowercase `SHA-256` hex digest, on hit.
    pub sha256: Option<String>,
    /// Archive byte count, on hit.
    pub bytes: u64,
    /// Destination path written, on hit.
    pub output_path: Option<PathBuf>,
    /// Source of result (`local_cache`, `remote_cache`, `miss`, `offline_bypass`).
    pub source: String,
}

/// Result returned by [`RemoteBinaryCacheClient::push`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteCachePushReport {
    /// Pushed cache key.
    pub key: RemoteCacheKey,
    /// `true` when the remote upload succeeded.
    pub pushed: bool,
    /// `true` when `--offline` skipped remote HTTP upload.
    pub offline_bypassed: bool,
    /// Verified lowercase `SHA-256` hex digest of the pushed `.tar.gz`.
    pub sha256: String,
    /// Uploaded archive byte count.
    pub bytes: u64,
}

/// Client for the optional shared remote `SwiftPM` / `XCFramework` binary cache.
///
/// Uses `ureq` with fail-closed `SHA-256` verification, `rustix` advisory `flock` locking,
/// atomic sibling temp-file writes, `--offline` bypass, and zero auth-token logging.
#[derive(Debug, Clone)]
pub struct RemoteBinaryCacheClient {
    config: RemoteCacheConfig,
    local_cache_dir: PathBuf,
    agent: ureq::Agent,
}

impl RemoteBinaryCacheClient {
    /// Constructs a [`RemoteBinaryCacheClient`] after validating `config`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when `config` fails URL or byte-limit validation.
    pub fn new(config: RemoteCacheConfig, local_cache_dir: PathBuf) -> Result<Self, XdevError> {
        config.validate()?;
        let ureq_cfg = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_body(Some(Duration::from_mins(10)))
            .build();
        Ok(Self {
            config,
            local_cache_dir,
            agent: ureq_cfg.into(),
        })
    }

    /// Constructs a client from [`EnvSnapshot`] and [`RemoteCacheEnv`], applying CLI overrides.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when the resulting cache configuration is invalid.
    pub fn from_env(
        project_dir: &Path,
        env: &EnvSnapshot,
        remote_env: &RemoteCacheEnv,
        url_override: Option<&str>,
        cache_dir_override: Option<&Path>,
        force_offline: bool,
    ) -> Result<Self, XdevError> {
        let build_root = resolve_build_root(project_dir, env);
        let local_dir = cache_dir_override.map_or_else(
            || resolve_shared_cache_dir(env, &build_root).join("remote-binary-cache"),
            Path::to_path_buf,
        );
        let base_url = url_override
            .map(str::to_owned)
            .or_else(|| remote_env.remote_cache_url.clone());
        let cfg = RemoteCacheConfig {
            base_url,
            token: remote_env.remote_cache_token.clone(),
            offline: env.xdev_offline || force_offline,
            max_entry_bytes: REMOTE_CACHE_BYTES_MAX,
        };
        Self::new(cfg, local_dir)
    }

    /// Reports non-secret remote and local cache status.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if `key` fails validation.
    pub fn status(
        &self,
        key: Option<&RemoteCacheKey>,
    ) -> Result<RemoteCacheStatusReport, XdevError> {
        let local_hit = if let Some(k) = key {
            k.validate()?;
            self.check_local_hit(k)?.is_some()
        } else {
            false
        };
        Ok(RemoteCacheStatusReport {
            configured: self.config.base_url.is_some(),
            base_url: self.config.base_url.clone(),
            has_auth_token: self.config.token.is_some(),
            network_mode: if self.config.offline {
                NetworkMode::Offline
            } else {
                NetworkMode::Online
            },
            local_cache_dir: self.local_cache_dir.clone(),
            local_hit,
        })
    }

    /// Pulls a verified `.tar.gz` archive for `key` into `dest_archive`, checking local cache
    /// first and failing closed on `SHA-256` mismatch or size limit violation.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] on invalid key, lock failure, HTTP error, or digest/size mismatch.
    pub fn pull(
        &self,
        key: &RemoteCacheKey,
        dest_archive: &Path,
    ) -> Result<RemoteCachePullReport, XdevError> {
        key.validate()?;
        let lock_path = self
            .local_cache_dir
            .join(format!("{}.lock", key.object_path()));
        let _lock = FlockGuard::acquire(&lock_path)?;

        if let Some((local_path, sha256, bytes)) = self.check_local_hit(key)? {
            copy_file_atomic(&local_path, dest_archive)?;
            return Ok(RemoteCachePullReport {
                key: key.clone(),
                hit: true,
                offline_bypassed: false,
                sha256: Some(sha256),
                bytes,
                output_path: Some(dest_archive.to_path_buf()),
                source: "local_cache".to_owned(),
            });
        }
        if self.config.offline {
            return Ok(RemoteCachePullReport {
                key: key.clone(),
                hit: false,
                offline_bypassed: true,
                sha256: None,
                bytes: 0,
                output_path: None,
                source: "offline_bypass".to_owned(),
            });
        }
        let Some(base) = self.config.base_url.as_deref() else {
            return Ok(RemoteCachePullReport {
                key: key.clone(),
                hit: false,
                offline_bypassed: false,
                sha256: None,
                bytes: 0,
                output_path: None,
                source: "miss".to_owned(),
            });
        };
        self.pull_from_remote_locked(base.trim_end_matches('/'), key, dest_archive)
    }

    /// Pushes `archive_path` to the configured remote binary cache under `key`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] on missing/oversized input, missing remote URL (when online), lock
    /// failure, or non-2xx HTTP responses.
    pub fn push(
        &self,
        key: &RemoteCacheKey,
        archive_path: &Path,
        artifact_name: &str,
    ) -> Result<RemoteCachePushReport, XdevError> {
        key.validate()?;
        if !archive_path.is_file() {
            return Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("cache push archive not found: {}", archive_path.display()),
            ));
        }
        let bytes = fs::metadata(archive_path)
            .map_err(|err| XdevError::io(archive_path, &err))?
            .len();
        if bytes == 0 || bytes > self.config.max_entry_bytes {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!(
                    "cache push archive must be 1..={} bytes (got {bytes})",
                    self.config.max_entry_bytes
                ),
            ));
        }
        let sha256 = sha256_file_streaming(archive_path)?;
        if self.config.offline {
            return Ok(RemoteCachePushReport {
                key: key.clone(),
                pushed: false,
                offline_bypassed: true,
                sha256,
                bytes,
            });
        }
        let base = self
            .config
            .base_url
            .as_deref()
            .map(|s| s.trim_end_matches('/'))
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    "XDEV_REMOTE_CACHE_URL (or --url) must be set for `xdev cache push`",
                )
            })?;

        self.push_to_remote(base, key, archive_path, artifact_name, &sha256, bytes)?;
        Ok(RemoteCachePushReport {
            key: key.clone(),
            pushed: true,
            offline_bypassed: false,
            sha256,
            bytes,
        })
    }

    fn check_local_hit(
        &self,
        key: &RemoteCacheKey,
    ) -> Result<Option<(PathBuf, String, u64)>, XdevError> {
        let local_obj = self.local_cache_dir.join(key.object_path());
        let sidecar = append_ext(&local_obj, ".sha256");
        if !local_obj.is_file() || !sidecar.is_file() {
            return Ok(None);
        }
        let expected = fs::read_to_string(&sidecar).map_err(|err| XdevError::io(&sidecar, &err))?;
        let want = expected.trim().to_ascii_lowercase();
        if want.len() != 64 {
            return Ok(None);
        }
        let got = sha256_file_streaming(&local_obj)?;
        if got != want {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "local binary cache checksum mismatch for {} (expected {want}, got {got})",
                    local_obj.display()
                ),
            ));
        }
        let bytes = fs::metadata(&local_obj)
            .map_err(|err| XdevError::io(&local_obj, &err))?
            .len();
        Ok(Some((local_obj, got, bytes)))
    }

    fn pull_from_remote_locked(
        &self,
        base: &str,
        key: &RemoteCacheKey,
        dest_archive: &Path,
    ) -> Result<RemoteCachePullReport, XdevError> {
        let manifest_url = format!("{base}/{}", key.manifest_path());
        let Some(manifest) = self.fetch_manifest(&manifest_url, key)? else {
            return Ok(RemoteCachePullReport {
                key: key.clone(),
                hit: false,
                offline_bypassed: false,
                sha256: None,
                bytes: 0,
                output_path: None,
                source: "miss".to_owned(),
            });
        };

        let local_obj = self.local_cache_dir.join(key.object_path());
        if let Some(parent) = local_obj.parent() {
            fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
        }
        let part_path = append_ext(&local_obj, ".part");
        let object_url = format!("{base}/{}", key.object_path());
        let dl_res = self.download_verified_archive(&object_url, &manifest, &part_path);
        if let Err(err) = dl_res {
            let _ = fs::remove_file(&part_path).ok();
            return Err(err);
        }

        let sidecar = append_ext(&local_obj, ".sha256");
        write_atomic_bytes(
            &sidecar,
            format!("{}\n", manifest.archive_sha256).as_bytes(),
        )?;
        fs::rename(&part_path, &local_obj).map_err(|err| XdevError::io(&local_obj, &err))?;
        copy_file_atomic(&local_obj, dest_archive)?;

        Ok(RemoteCachePullReport {
            key: key.clone(),
            hit: true,
            offline_bypassed: false,
            sha256: Some(manifest.archive_sha256),
            bytes: manifest.archive_bytes,
            output_path: Some(dest_archive.to_path_buf()),
            source: "remote_cache".to_owned(),
        })
    }

    fn fetch_manifest(
        &self,
        manifest_url: &str,
        key: &RemoteCacheKey,
    ) -> Result<Option<RemoteCacheManifest>, XdevError> {
        let mut req = self.agent.get(manifest_url);
        if let Some(tok) = &self.config.token {
            req = req.header("Authorization", &format!("Bearer {}", tok.expose_secret()));
        }
        let resp = req.call().map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("remote cache manifest request failed for {manifest_url}: {err}"),
            )
        })?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            return Err(XdevError::new(
                ErrorCode::IoError,
                format!("remote cache manifest HTTP {status} for {manifest_url}"),
            ));
        }
        let mut raw = Vec::new();
        resp.into_body()
            .into_reader()
            .take(MANIFEST_JSON_BYTES_MAX.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|err| {
                XdevError::new(
                    ErrorCode::IoError,
                    format!("failed reading remote cache manifest body: {err}"),
                )
            })?;
        if u64::try_from(raw.len()).unwrap_or(u64::MAX) > MANIFEST_JSON_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                "remote cache manifest exceeded 1 MiB limit",
            ));
        }
        let manifest: RemoteCacheManifest = serde_json::from_slice(&raw).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("invalid remote cache manifest JSON: {err}"),
            )
        })?;
        validate_remote_manifest(&manifest, key, self.config.max_entry_bytes)?;
        Ok(Some(manifest))
    }

    fn download_verified_archive(
        &self,
        object_url: &str,
        manifest: &RemoteCacheManifest,
        part_path: &Path,
    ) -> Result<(), XdevError> {
        let mut req = self.agent.get(object_url);
        if let Some(tok) = &self.config.token {
            req = req.header("Authorization", &format!("Bearer {}", tok.expose_secret()));
        }
        let resp = req.call().map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("remote cache archive GET failed for {object_url}: {err}"),
            )
        })?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(XdevError::new(
                ErrorCode::IoError,
                format!("remote cache archive HTTP {status} for {object_url}"),
            ));
        }

        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(part_path)
            .map_err(|err| XdevError::io(part_path, &err))?;
        let mut reader = resp
            .into_body()
            .into_reader()
            .take(self.config.max_entry_bytes.saturating_add(1));
        let mut buf = vec![0u8; STREAM_BUF_BYTES].into_boxed_slice();
        let mut total: u64 = 0;
        loop {
            let read = reader.read(&mut buf).map_err(|err| {
                XdevError::new(
                    ErrorCode::IoError,
                    format!("cache archive read error: {err}"),
                )
            })?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            if total > self.config.max_entry_bytes {
                return Err(XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    format!(
                        "remote cache archive exceeded {} byte cap",
                        self.config.max_entry_bytes
                    ),
                ));
            }
            if let Some(chunk) = buf.get(..read) {
                file.write_all(chunk)
                    .map_err(|err| XdevError::io(part_path, &err))?;
            }
        }
        file.sync_all()
            .map_err(|err| XdevError::io(part_path, &err))?;
        drop(file);

        let actual_sha = sha256_file_streaming(part_path)?;
        if total != manifest.archive_bytes || actual_sha != manifest.archive_sha256 {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "remote cache SHA-256/size verification failed (expected {}/{} bytes, got {actual_sha}/{total} bytes)",
                    manifest.archive_sha256, manifest.archive_bytes
                ),
            ));
        }
        Ok(())
    }

    fn push_to_remote(
        &self,
        base: &str,
        key: &RemoteCacheKey,
        archive_path: &Path,
        artifact_name: &str,
        sha256: &str,
        bytes: u64,
    ) -> Result<(), XdevError> {
        let lock_path = self
            .local_cache_dir
            .join(format!("{}.lock", key.object_path()));
        let _lock = FlockGuard::acquire(&lock_path)?;
        let local_obj = self.local_cache_dir.join(key.object_path());
        copy_file_atomic(archive_path, &local_obj)?;
        write_atomic_bytes(
            &append_ext(&local_obj, ".sha256"),
            format!("{sha256}\n").as_bytes(),
        )?;

        let object_url = format!("{base}/{}", key.object_path());
        let file = File::open(archive_path).map_err(|err| XdevError::io(archive_path, &err))?;
        let mut put_obj = self
            .agent
            .put(&object_url)
            .header("Content-Type", "application/octet-stream")
            .header("X-Content-SHA256", sha256);
        if let Some(tok) = &self.config.token {
            put_obj = put_obj.header("Authorization", &format!("Bearer {}", tok.expose_secret()));
        }
        let obj_resp = put_obj.send(file).map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("remote cache archive PUT failed for {object_url}: {err}"),
            )
        })?;
        check_put_status(obj_resp.status().as_u16(), &object_url)?;

        let manifest = RemoteCacheManifest {
            schema_version: 1,
            key: key.clone(),
            archive_sha256: sha256.to_owned(),
            archive_bytes: bytes,
            artifact_name: artifact_name.to_owned(),
            xdev_version: XDEV_VERSION.to_owned(),
        };
        let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed encoding remote cache manifest: {err}"),
            )
        })?;
        let manifest_url = format!("{base}/{}", key.manifest_path());
        let mut put_man = self
            .agent
            .put(&manifest_url)
            .header("Content-Type", "application/json");
        if let Some(tok) = &self.config.token {
            put_man = put_man.header("Authorization", &format!("Bearer {}", tok.expose_secret()));
        }
        let man_resp = put_man.send(&manifest_json[..]).map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("remote cache manifest PUT failed for {manifest_url}: {err}"),
            )
        })?;
        check_put_status(man_resp.status().as_u16(), &manifest_url)
    }
}

fn validate_remote_manifest(
    manifest: &RemoteCacheManifest,
    expected_key: &RemoteCacheKey,
    max_bytes: u64,
) -> Result<(), XdevError> {
    if manifest.schema_version != 1 || manifest.key != *expected_key {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "remote cache manifest schema_version or key mismatch",
        ));
    }
    if manifest.archive_bytes == 0 || manifest.archive_bytes > max_bytes {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "remote cache manifest archive_bytes out of bounds: {}",
                manifest.archive_bytes
            ),
        ));
    }
    if manifest.archive_sha256.len() != 64
        || !manifest
            .archive_sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "remote cache manifest archive_sha256 must be 64 lowercase hex characters",
        ));
    }
    Ok(())
}

fn check_put_status(status: u16, url: &str) -> Result<(), XdevError> {
    if matches!(status, 200 | 201 | 204) {
        return Ok(());
    }
    Err(XdevError::new(
        ErrorCode::IoError,
        format!("remote cache PUT returned HTTP {status} for {url}"),
    ))
}

fn append_ext(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Writes `bytes` atomically via a sibling temp file, `sync_all`, and rename.
///
/// # Errors
///
/// Returns [`XdevError`] if creating, syncing, or renaming the destination fails.
pub fn write_atomic_bytes(dest: &Path, bytes: &[u8]) -> Result<(), XdevError> {
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.file_type().is_symlink()
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("refusing symlink at atomic output path: {}", dest.display()),
        ));
    }
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
    }
    let tmp = append_ext(dest, &format!(".tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)
        .map_err(|err| XdevError::io(&tmp, &err))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp).ok();
        return Err(XdevError::io(&tmp, &err));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp).ok();
        return Err(XdevError::io(dest, &err));
    }
    Ok(())
}

fn copy_file_atomic(src: &Path, dest: &Path) -> Result<(), XdevError> {
    if fs::canonicalize(src).ok() == fs::canonicalize(dest).ok() && dest.exists() {
        return Ok(());
    }
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.file_type().is_symlink()
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("refusing symlink at destination path: {}", dest.display()),
        ));
    }
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
    }
    let tmp = append_ext(dest, &format!(".tmp.{}", std::process::id()));
    let mut reader = File::open(src).map_err(|err| XdevError::io(src, &err))?;
    let mut writer = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)
        .map_err(|err| XdevError::io(&tmp, &err))?;
    let mut buf = vec![0u8; STREAM_BUF_BYTES].into_boxed_slice();
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|err| XdevError::io(src, &err))?;
        if n == 0 {
            break;
        }
        if let Some(chunk) = buf.get(..n)
            && let Err(err) = writer.write_all(chunk)
        {
            let _ = fs::remove_file(&tmp).ok();
            return Err(XdevError::io(&tmp, &err));
        }
    }
    if let Err(err) = writer.sync_all() {
        let _ = fs::remove_file(&tmp).ok();
        return Err(XdevError::io(&tmp, &err));
    }
    drop(writer);
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp).ok();
        return Err(XdevError::io(dest, &err));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    struct MockRunner;

    impl ShardCommandRunner for MockRunner {
        fn run_shard(&self, shard: &TestShard) -> Result<ShardRunOutput, XdevError> {
            let lcov = match shard.shard_index {
                0 => "SF:src/Auth.swift\nDA:10,1\nDA:11,0\nLF:2\nLH:1\nend_of_record\n",
                _ => "SF:src/Auth.swift\nDA:10,0\nDA:11,1\nLF:2\nLH:1\nend_of_record\n",
            };
            Ok(ShardRunOutput {
                shard_index: shard.shard_index,
                device_id: shard.device_id.clone(),
                passed: true,
                lcov_raw: Some(lcov.to_owned()),
                duration_ms: 5,
                summary: "ok".to_owned(),
            })
        }
    }

    #[test]
    fn runs_sharded_tests_merges_lcov_and_enforces_coverage_gate() {
        let dir = TempDir::new().unwrap();
        let merged_path = dir.path().join("coverage/merged.lcov");
        let req = ShardedTestRequest {
            devices: vec!["sim-1".to_owned(), "sim-2".to_owned()],
            tests: vec![
                TestCaseSpec {
                    id: "AuthTests/testA".to_owned(),
                    estimated_duration_ms: 100,
                },
                TestCaseSpec {
                    id: "AuthTests/testB".to_owned(),
                    estimated_duration_ms: 100,
                },
            ],
            strategy: ShardStrategy::RoundRobin,
            min_coverage_pct: Some(100.0),
            merged_lcov_output: Some(merged_path.clone()),
        };
        let report = run_sharded_tests(&req, &MockRunner).unwrap();
        assert!(report.all_passed);
        assert_eq!(report.coverage.lines_hit, 2);
        assert_eq!(report.coverage.lines_found, 2);
        assert!(merged_path.is_file());
    }
}
