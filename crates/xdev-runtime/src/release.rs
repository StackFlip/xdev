//! Release `.ipa` build/upload handoff, sharded `XCTest`/`XCUITest` execution with `LCOV`
//! coverage merging, and `ureq` + `rustix` `flock` remote binary cache client.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, flock};
use sha2::{Digest, Sha256};
use xdev_core::cli::XDEV_VERSION;
use xdev_core::codesign::strip_embedded_framework_dev_files;
use xdev_core::detect::detect_project;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BuildCachePolicy, BuildConfiguration, BundlerPolicy, DeviceSelector, HostPlatform,
    InstallPolicy, NetworkMode, OutputFormat, ProjectKind, RebundlePolicy, RunIosOptions,
};
use xdev_core::overlay::{SafeOutputRoot, StagedFile, StagingDir, retry_interrupted};
use xdev_core::release::{
    CoverageSummary, ExportMethod, IpaPackageReport, LcovRecord, REMOTE_CACHE_BYTES_MAX,
    RedactedCacheToken, ReleaseBuildOptions, ReleaseValidationReport, RemoteCacheConfig,
    RemoteCacheKey, RemoteCacheManifest, ShardStrategy, TestCaseSpec, TestShard,
    app_executable_name, emit_lcov, enforce_min_coverage, merge_lcov_reports, package_app_to_ipa,
    parse_lcov, plan_test_shards, sha256_file_streaming, summarize_lcov, validate_release_ipa,
};

use crate::artifacts::{
    DownloadError, HTTP_IDLE_TIMEOUT, RETRY_DELAY, hex_lower, is_transient_status, request_archive,
    retry_download,
};
use crate::bare_rn::run_linux_bare_rn_build;
use crate::build_common::{
    copy_app_bundle_to, format_duration_compact, resolve_build_root, resolve_shared_cache_dir,
};
use crate::debug_symbols::{
    DebugSymbolsReport, SymbolTools, UnstrippedBinary, separate_debug_symbols,
};
use crate::expo_build::run_linux_expo_build;
use crate::hermes::{is_bytecode, matching_source_map};
use crate::lazy_toolchain::LazyToolchain;
use crate::nitro_ui::run_linux_nitro_ui_build;
use crate::nitro_ui::shell_single_quote;
use crate::toolchain::{EnvSnapshot, ToolchainProbe, child_stderr_stdio};

/// Maximum number of concurrent test shards accepted by [`run_sharded_tests`].
pub const TEST_SHARDS_MAX: usize = 32;

const PROFILE_BYTES_MAX: u64 = 4 * 1024 * 1024;
const MANIFEST_JSON_BYTES_MAX: u64 = 1024 * 1024;
const STREAM_BUF_BYTES: usize = 64 * 1024;

/// Explicit release, remote cache, and `RPC` environment settings captured once at process entry.
#[derive(Clone, Default, PartialEq, Eq)]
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

impl std::fmt::Debug for RemoteCacheEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteCacheEnv")
            .field("configured", &self.remote_cache_url.is_some())
            .field("remote_cache_token", &self.remote_cache_token)
            .finish_non_exhaustive()
    }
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
    /// `.dSYM` bundles written beside the `.ipa`, when `xdev` built a `Release` app itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debug_symbols: Option<DebugSymbolsReport>,
    /// Form of the packaged `main.jsbundle`, when the app has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub javascript: Option<JavaScriptFormat>,
    /// Source map of the bytecode, written beside the `.dSYM` bundles.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_map: Option<PathBuf>,
}

/// Form in which a packaged app carries its JavaScript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JavaScriptFormat {
    /// Compiled ahead of time by `hermesc`.
    HermesBytecode,
    /// Source text that the app parses at every launch.
    Source,
}

impl JavaScriptFormat {
    fn of_app(app: &Path) -> Option<Self> {
        let bundle = app.join("main.jsbundle");
        bundle.is_file().then(|| {
            if is_bytecode(&bundle) {
                Self::HermesBytecode
            } else {
                Self::Source
            }
        })
    }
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
    toolchain: &LazyToolchain,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
) -> Result<ReleaseBuildReport, XdevError> {
    let build_root = resolve_build_root(&options.project_dir, env);
    if options.dry_run {
        return plan_dry_run_release_build(options, toolchain.host(), &build_root);
    }

    let total_started = Instant::now();
    let t_build = Instant::now();
    let (app_name, bundle_id, built_app) = resolve_or_build_app_bundle(options, toolchain, env)?;
    let build_dur = t_build.elapsed();

    let t_archive = Instant::now();
    // An app passed with --app-bundle is packaged exactly as given.
    let slim = options.app_bundle.is_none() && options.configuration == BuildConfiguration::Release;
    let (bundle_to_pack, _stage_guard) = stage_bundle(
        &built_app,
        options.provisioning_profile.as_deref(),
        slim,
        &build_root,
    )?;

    let ipa_path = if let Some(output) = &options.output {
        output.clone()
    } else {
        SafeOutputRoot::open_or_create(&build_root)?
            .assert_contained(&Path::new("release").join(format!("{app_name}.ipa")))?
    };
    xdev_core::overlay::artifact_destination(&built_app, &ipa_path)?;
    let source_map = if slim {
        keep_source_map(&build_root, &bundle_to_pack, &ipa_path)?
    } else {
        None
    };
    let debug_symbols = slim
        .then(|| slim_release_bundle(&bundle_to_pack, &ipa_path, toolchain, env))
        .transpose()?;
    let (pkg, validation) = package_release(&bundle_to_pack, &ipa_path, options)?;
    let archive_dur = t_archive.elapsed();

    let mut upload_dur: Option<Duration> = None;
    if options.upload {
        let t_upload = Instant::now();
        invoke_xtoolbox_upload(&pkg.ipa_path, env, remote_env, options.output_format)
            .map_err(|err| annotate_upload_failure_with_ipa(&err, &pkg.ipa_path))?;
        upload_dur = Some(t_upload.elapsed());
    }

    if options.output_format == OutputFormat::Human {
        print_timing(build_dur, archive_dur, upload_dur, total_started.elapsed());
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
        debug_symbols,
        javascript: JavaScriptFormat::of_app(&bundle_to_pack),
        source_map,
    })
}

fn print_timing(build: Duration, archive: Duration, upload: Option<Duration>, total: Duration) {
    let upload = upload.map_or_else(String::new, |upload| {
        format!(" | upload {}", format_duration_compact(upload))
    });
    let mut err = std::io::stderr();
    drop(writeln!(
        err,
        "Timing: build {} | archive {}{upload} | total {}",
        format_duration_compact(build),
        format_duration_compact(archive),
        format_duration_compact(total)
    ));
    drop(err.flush());
}

/// Copies the source map of the packaged JavaScript next to the debug symbols.
fn keep_source_map(
    build_root: &Path,
    app: &Path,
    ipa: &Path,
) -> Result<Option<PathBuf>, XdevError> {
    let Some(map) = matching_source_map(build_root, app) else {
        return Ok(None);
    };
    let directory = ipa.with_extension("dSYMs");
    fs::create_dir_all(&directory).map_err(|err| XdevError::io(&directory, &err))?;
    let dest = directory.join("main.jsbundle.map");
    let bytes = fs::read(&map).map_err(|err| XdevError::io(&map, &err))?;
    write_atomic_bytes(&dest, &bytes)?;
    Ok(Some(dest))
}

/// Removes everything from a staged app that only a developer needs: the frameworks' headers and
/// modules, and the debug symbols, which go to `<ipa name>.dSYMs` beside the `.ipa`.
///
/// A problem with the symbols never stops a release. The app then keeps them, and the report says
/// why.
fn slim_release_bundle(
    app: &Path,
    ipa: &Path,
    toolchain: &LazyToolchain,
    env: &EnvSnapshot,
) -> Result<DebugSymbolsReport, XdevError> {
    strip_embedded_framework_dev_files(app)?;
    let executable = app_executable_name(app)?;
    let directory = ipa.with_extension("dSYMs");
    let reason = match SymbolTools::find(toolchain.probe(), env) {
        Ok(tools) => match separate_debug_symbols(app, &executable, &directory, &tools) {
            Ok(report) => return Ok(report),
            Err(err) => err.message().to_owned(),
        },
        Err(tool) => format!("{tool} was not found"),
    };
    Ok(DebugSymbolsReport {
        directory,
        bundles: Vec::new(),
        bytes_removed: 0,
        unstripped: vec![UnstrippedBinary {
            binary: executable,
            reason,
        }],
    })
}

fn package_release(
    app: &Path,
    dest: &Path,
    options: &ReleaseBuildOptions,
) -> Result<(IpaPackageReport, Option<ReleaseValidationReport>), XdevError> {
    if dest.is_symlink() || dest.is_dir() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "unsafe output IPA path",
        ));
    }
    if options.no_verify {
        return Ok((package_app_to_ipa(app, dest)?, None));
    }
    let parent = dest
        .parent()
        .ok_or_else(|| XdevError::new(ErrorCode::InvalidArgument, "invalid IPA path"))?;
    let stage = StagingDir::create(parent)?;
    let archive = stage.path().join("release.ipa");
    let mut pkg = package_app_to_ipa(app, &archive)?;
    let require_signed = options.export_method == ExportMethod::AppStore
        && options.configuration == BuildConfiguration::Release;
    let mut validation = validate_release_ipa(&archive, options.export_method, require_signed)?;
    fs::rename(&archive, dest).map_err(|err| XdevError::io(dest, &err))?;
    dest.clone_into(&mut pkg.ipa_path);
    dest.clone_into(&mut validation.ipa_path);
    Ok((pkg, Some(validation)))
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
        debug_symbols: None,
        javascript: None,
        source_map: None,
    })
}

fn resolve_or_build_app_bundle(
    options: &ReleaseBuildOptions,
    toolchain: &LazyToolchain,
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

    let summary = detect_project(&options.project_dir, toolchain.host())?;
    if toolchain.host() != HostPlatform::Linux {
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
        build_dir: None,
        dev_client_ipa: None,
        build_cache: BuildCachePolicy::Reuse,
        install: InstallPolicy::SkipInstall,
        bundler: BundlerPolicy::Skip,
        rebundle: RebundlePolicy::Default,
        simulator: false,
        sim_os: None,
        sim_arch: None,
        skip_preflight: false,
        output_format: options.output_format,
    };
    dispatch_linux_release_build(summary.kind, &run_opts, toolchain.probe(), env)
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
        ProjectKind::SwiftPackage if run_opts.project_dir.join("xtool.yml").is_file() => {
            run_ecosystem_release_build(kind, run_opts, probe, env)
        }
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
        ProjectKind::SwiftPackage => {
            crate::ecosystem::run_linux_swift_package_build(run_opts, probe, env)?
        }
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

/// Copies the app into a private directory when it is about to change, and embeds the profile.
fn stage_bundle(
    src_app: &Path,
    profile_opt: Option<&Path>,
    always_copy: bool,
    build_root: &Path,
) -> Result<(PathBuf, Option<StagingDir>), XdevError> {
    let profile = profile_opt.map(read_profile).transpose()?;
    if profile.is_none() && !always_copy {
        return Ok((src_app.to_path_buf(), None));
    }
    let build = SafeOutputRoot::open_or_create(build_root)?;
    let stage = StagingDir::create(build.path())?;
    let safe_stage = SafeOutputRoot::open_or_create(stage.path())?;
    let app_name = src_app.file_name().map_or_else(
        || "App.app".to_owned(),
        |s| s.to_string_lossy().into_owned(),
    );
    let staged_app = safe_stage.path().join(&app_name);
    copy_app_bundle_to(src_app, &staged_app)?;
    if let Some(bytes) = profile {
        safe_stage.write_if_changed(&staged_app.join("embedded.mobileprovision"), &bytes)?;
    }
    Ok((staged_app, Some(stage)))
}

fn read_profile(profile_path: &Path) -> Result<Vec<u8>, XdevError> {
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
    let mut profile_bytes = Vec::new();
    File::open(profile_path)
        .and_then(|file| {
            file.take(PROFILE_BYTES_MAX + 1)
                .read_to_end(&mut profile_bytes)
        })
        .map_err(|err| XdevError::io(profile_path, &err))?;
    if profile_bytes.len() as u64 != meta.len() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "provisioning profile changed during staging",
        ));
    }
    Ok(profile_bytes)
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

/// Formats a copy-paste-safe manual `xtoolbox upload <ipa-path>` retry command.
#[must_use]
pub fn format_xtoolbox_upload_command(ipa_path: &Path) -> String {
    let raw = ipa_path.to_string_lossy();
    let shell_safe = !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'));
    let arg = if shell_safe {
        raw.into_owned()
    } else {
        shell_single_quote(&raw)
    };
    format!("xtoolbox upload {arg}")
}

fn annotate_upload_failure_with_ipa(err: &XdevError, ipa_path: &Path) -> XdevError {
    let retry_cmd = format_xtoolbox_upload_command(ipa_path);
    let message = format!(
        "{}; completed IPA preserved at {}",
        err.message(),
        ipa_path.display()
    );
    let hint = match err.hint() {
        Some(existing) if !existing.is_empty() => {
            format!("retry upload with `{retry_cmd}`; {existing}")
        }
        _ => format!("retry upload with `{retry_cmd}`"),
    };
    XdevError::new(err.code(), message).with_hint(hint)
}

fn invoke_xtoolbox_upload(
    ipa_path: &Path,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
    output_format: OutputFormat,
) -> Result<(), XdevError> {
    let xtoolbox_bin = resolve_xtoolbox_bin(env, remote_env).ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "xtoolbox executable not found for --upload",
        )
        .with_hint("install xtoolbox or set XTOOLBOX_BIN=/path/to/xtoolbox")
    })?;
    let mut cmd = Command::new(&xtoolbox_bin);
    cmd.arg("upload")
        .arg(ipa_path)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .stdin(Stdio::null());
    if output_format == OutputFormat::Human {
        cmd.stdout(child_stderr_stdio()).stderr(Stdio::inherit());
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    if let Some(home) = &env.xtoolbox_home {
        cmd.env("XTOOLBOX_HOME", home);
    }
    if let Some(data_dir) = &env.xtoolbox_data_dir {
        cmd.env("XTOOLBOX_DATA_DIR", data_dir);
    }
    if let Some(cache_dir) = &env.xtoolbox_cache_dir {
        cmd.env("XTOOLBOX_CACHE_DIR", cache_dir);
    }
    let status = cmd.status().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed running {} upload: {err}", xtoolbox_bin.display()),
        )
    })?;
    if !status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("xtoolbox upload failed (status {status})"),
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
            .env_remove("XDEV_REMOTE_CACHE_TOKEN")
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
                xdev_core::debug::redact_sensitive_text(&String::from_utf8_lossy(&out.stderr))
                    .trim()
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
        retry_interrupted(|| {
            flock(&file, FlockOperation::LockExclusive).map_err(std::io::Error::from)
        })
        .map_err(|err| {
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
        drop(retry_interrupted(|| {
            flock(&self.file, FlockOperation::Unlock).map_err(std::io::Error::from)
        }));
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
    response_timeout: Duration,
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
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(15)))
            // ureq restarts this limit on every read, so a slow body may take any total time.
            .timeout_recv_body(Some(HTTP_IDLE_TIMEOUT))
            .build();
        Ok(Self {
            config,
            local_cache_dir,
            agent: ureq_cfg.into(),
            response_timeout: HTTP_IDLE_TIMEOUT,
        })
    }

    /// Builds an authorized GET that fails when the server sends no response headers in time.
    fn get(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        // For a request without a body, ureq applies this limit to the wait for response
        // headers too. On the shared agent it would also limit the total time of uploads.
        let mut req = self
            .agent
            .get(url)
            .config()
            .timeout_send_request(Some(self.response_timeout))
            .build();
        if let Some(tok) = &self.config.token {
            req = req.header("Authorization", &format!("Bearer {}", tok.expose_secret()));
        }
        req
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
            if self.local_cache_dir.join(k.object_path()).exists() {
                let _lock = self.lock_entry(k)?;
                self.check_local_hit(k)?.is_some()
            } else {
                false
            }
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

    fn lock_entry(&self, key: &RemoteCacheKey) -> Result<FlockGuard, XdevError> {
        let root = SafeOutputRoot::open_or_create(&self.local_cache_dir)?;
        let obj = root.assert_contained(Path::new(&key.object_path()))?;
        root.assert_contained(&append_ext(&obj, ".sha256"))?;
        let lock_path = root.assert_contained(&append_ext(&obj, ".lock"))?;
        FlockGuard::acquire(&lock_path)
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
        let _lock = self.lock_entry(key)?;

        if let Some((local_path, sha256, bytes)) = self.check_local_hit(key)? {
            copy_file_atomic(&local_path, dest_archive, &sha256, bytes)?;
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
        let bytes = fs::metadata(&local_obj)
            .map_err(|err| XdevError::io(&local_obj, &err))?
            .len();
        if bytes == 0 || bytes > self.config.max_entry_bytes {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                "invalid local cache archive size",
            ));
        }
        let mut expected = String::new();
        File::open(&sidecar)
            .and_then(|file| file.take(67).read_to_string(&mut expected))
            .map_err(|err| XdevError::io(&sidecar, &err))?;
        let want = expected.trim().to_ascii_lowercase();
        if expected.len() > 66 || want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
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
        let object_url = format!("{base}/{}", key.object_path());
        let (stage, output) =
            self.download_verified_archive(&object_url, &manifest, &local_obj, dest_archive)?;
        stage.publish(&local_obj)?;
        let sidecar = append_ext(&local_obj, ".sha256");
        write_atomic_bytes(
            &sidecar,
            format!("{}\n", manifest.archive_sha256).as_bytes(),
        )?;
        output.publish(dest_archive)?;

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
        let Some(raw) = retry_download(0, RETRY_DELAY, |_| self.read_manifest(manifest_url))?
        else {
            return Ok(None);
        };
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

    fn read_manifest(&self, url: &str) -> Result<Option<Vec<u8>>, DownloadError> {
        let resp = self.get(url).call().map_err(|_| {
            DownloadError::Retryable(XdevError::new(
                ErrorCode::IoError,
                "remote cache manifest request failed",
            ))
        })?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            let err = XdevError::new(
                ErrorCode::IoError,
                format!("remote cache manifest HTTP {status}"),
            );
            return Err(if is_transient_status(status) {
                DownloadError::Retryable(err)
            } else {
                DownloadError::Fatal(err)
            });
        }
        let mut raw = Vec::new();
        resp.into_body()
            .into_reader()
            .take(MANIFEST_JSON_BYTES_MAX.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|_| {
                DownloadError::Retryable(XdevError::new(
                    ErrorCode::IoError,
                    "failed reading remote cache manifest body",
                ))
            })?;
        Ok(Some(raw))
    }

    fn download_verified_archive(
        &self,
        object_url: &str,
        manifest: &RemoteCacheManifest,
        local_obj: &Path,
        dest: &Path,
    ) -> Result<(StagedFile, StagedFile), XdevError> {
        if dest.is_symlink() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "refusing symlink at cache destination",
            ));
        }
        let mut download = CacheDownload::new(local_obj, dest)?;
        let total = retry_download(0, RETRY_DELAY, |bytes| {
            let (response, expected_len) = request_archive(self.get(object_url), *bytes)?;
            // A 200 after Range or a fresh GET after 416 replaces the whole prefix.
            if *bytes == 0 || response.status().as_u16() == 200 {
                if download.started {
                    download = CacheDownload::new(local_obj, dest).map_err(DownloadError::Fatal)?;
                }
                *bytes = 0;
            }
            let start = *bytes;
            let cap = self.config.max_entry_bytes;
            let remaining = cap.saturating_sub(start).saturating_add(1);
            download.receive(
                response.into_body().into_reader().take(remaining),
                bytes,
                cap,
            )?;
            if expected_len.is_some_and(|len| bytes.saturating_sub(start) != len) {
                return Err(DownloadError::Retryable(XdevError::new(
                    ErrorCode::IoError,
                    "truncated remote cache archive",
                )));
            }
            Ok(*bytes)
        })?;
        let actual_sha = hex_lower(&download.hasher.finalize());
        if total != manifest.archive_bytes || actual_sha != manifest.archive_sha256 {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "remote cache SHA-256/size verification failed (expected {}/{} bytes, got {actual_sha}/{total} bytes)",
                    manifest.archive_sha256, manifest.archive_bytes
                ),
            ));
        }
        for (stage, file) in [&download.cache, &download.output] {
            file.sync_all()
                .map_err(|err| XdevError::io(stage.path(), &err))?;
        }
        Ok((download.cache.0, download.output.0))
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
        let _lock = self.lock_entry(key)?;
        let local_obj = self.local_cache_dir.join(key.object_path());
        copy_file_atomic(archive_path, &local_obj, sha256, bytes)?;
        write_atomic_bytes(
            &append_ext(&local_obj, ".sha256"),
            format!("{sha256}\n").as_bytes(),
        )?;

        let object_url = format!("{base}/{}", key.object_path());
        let file = File::open(&local_obj).map_err(|err| XdevError::io(&local_obj, &err))?;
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

/// Both private files receive exactly the bytes hashed against the original manifest.
/// Neither path is published until the entire response has verified.
struct CacheDownload {
    cache: (StagedFile, File),
    output: (StagedFile, File),
    hasher: Sha256,
    started: bool,
}

impl CacheDownload {
    fn new(cache: &Path, output: &Path) -> Result<Self, XdevError> {
        Ok(Self {
            cache: StagedFile::create(cache)?,
            output: StagedFile::create(output)?,
            hasher: Sha256::new(),
            started: false,
        })
    }

    fn receive(
        &mut self,
        mut reader: impl Read,
        bytes: &mut u64,
        cap: u64,
    ) -> Result<(), DownloadError> {
        let mut buf = vec![0u8; STREAM_BUF_BYTES].into_boxed_slice();
        loop {
            let read = retry_interrupted(|| reader.read(&mut buf)).map_err(|_| {
                DownloadError::Retryable(XdevError::new(
                    ErrorCode::IoError,
                    "cache archive read error",
                ))
            })?;
            if read == 0 {
                return Ok(());
            }
            *bytes = bytes.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            if *bytes > cap {
                return Err(DownloadError::Fatal(XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    format!("remote cache archive exceeded {cap} byte cap"),
                )));
            }
            if let Some(chunk) = buf.get(..read) {
                for (stage, file) in [&mut self.cache, &mut self.output] {
                    file.write_all(chunk)
                        .map_err(|err| DownloadError::Fatal(XdevError::io(stage.path(), &err)))?;
                }
                self.hasher.update(chunk);
                self.started = true;
            }
        }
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
    StagedFile::write(dest, bytes)
}

fn copy_file_atomic(src: &Path, dest: &Path, digest: &str, bytes: u64) -> Result<(), XdevError> {
    if dest.is_symlink() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "refusing symlink at cache destination",
        ));
    }
    let (stage, mut writer) = StagedFile::create(dest)?;
    let mut reader = File::open(src)
        .map_err(|err| XdevError::io(src, &err))?
        .take(bytes.saturating_add(1));
    let mut buf = vec![0u8; STREAM_BUF_BYTES].into_boxed_slice();
    loop {
        let n =
            retry_interrupted(|| reader.read(&mut buf)).map_err(|err| XdevError::io(src, &err))?;
        if n == 0 {
            break;
        }
        if let Some(chunk) = buf.get(..n) {
            writer
                .write_all(chunk)
                .map_err(|err| XdevError::io(dest, &err))?;
        }
    }
    writer.sync_all().map_err(|err| XdevError::io(dest, &err))?;
    if reader.limit() != 1 || sha256_file_streaming(stage.path())? != digest {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "cache archive changed during copy",
        ));
    }
    stage.publish(dest)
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

    #[test]
    fn failed_cache_copy_keeps_previous_output_and_removes_temporary_file() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("incoming");
        let dst = dir.path().join("cached");
        fs::write(&src, b"new").unwrap();
        fs::write(&dst, b"old").unwrap();
        assert!(copy_file_atomic(&src, &dst, "wrong", 3).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn cache_rejects_credential_urls_and_loopback_lookalikes_without_logging_secrets() {
        let marker = "opaque123";
        let token = RedactedCacheToken::new(marker).unwrap();
        for url in [
            "http://localhost.example.org",
            "http://127.0.0.12:80",
            "http://[::1].example",
            "https://example.org/?key=opaque123",
            "https://opaque123@example.org",
            "https://example.org/#opaque123",
            "https://example.org/opaque123",
        ] {
            let env = RemoteCacheEnv {
                remote_cache_url: Some(url.to_owned()),
                remote_cache_token: Some(token.clone()),
                ..RemoteCacheEnv::default()
            };
            let config = RemoteCacheConfig {
                base_url: env.remote_cache_url.clone(),
                token: env.remote_cache_token.clone(),
                ..RemoteCacheConfig::default()
            };
            let err = config.validate().unwrap_err();
            assert!(!format!("{config:?} {env:?} {err:?}").contains(marker));
        }
        for url in [
            "http://localhost:8080/path",
            "http://127.0.0.1",
            "http://[::1]:8080",
        ] {
            assert!(
                RemoteCacheConfig {
                    base_url: Some(url.into()),
                    ..RemoteCacheConfig::default()
                }
                .validate()
                .is_ok()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn profile_staging_cleans_up_after_copy_failure() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        fs::create_dir(&app).unwrap();
        let profile = dir.path().join("profile");
        fs::write(&profile, b"opaque").unwrap();
        let build = dir.path().join("build");
        let _socket = std::os::unix::net::UnixListener::bind(app.join("socket")).unwrap();
        assert!(stage_bundle(&app, Some(&profile), false, &build).is_err());
        assert_eq!(fs::read_dir(&build).unwrap().count(), 0);
    }

    #[test]
    fn release_profile_is_synced_into_the_staged_bundle() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        fs::create_dir(&app).unwrap();
        let profile = dir.path().join("profile");
        fs::write(&profile, b"opaque").unwrap();
        let before = xdev_core::overlay::staged_files_synced();
        let (staged, _guard) =
            stage_bundle(&app, Some(&profile), false, &dir.path().join("build")).unwrap();
        assert_eq!(xdev_core::overlay::staged_files_synced(), before + 1);
        assert!(staged.join("embedded.mobileprovision").is_file());
    }

    #[test]
    fn annotate_upload_failure_preserves_ipa_path_and_formats_retry_command() {
        let plain = Path::new("/tmp/release/Demo.ipa");
        assert_eq!(
            format_xtoolbox_upload_command(plain),
            "xtoolbox upload /tmp/release/Demo.ipa"
        );
        let spaced = Path::new("/tmp/my app/Demo.ipa");
        assert_eq!(
            format_xtoolbox_upload_command(spaced),
            "xtoolbox upload '/tmp/my app/Demo.ipa'"
        );
        let base = XdevError::new(ErrorCode::IoError, "xtoolbox upload failed (status 1)");
        let annotated = annotate_upload_failure_with_ipa(&base, plain);
        assert!(annotated.message().contains("upload failed"));
        assert!(annotated.message().contains("/tmp/release/Demo.ipa"));
        assert!(
            annotated
                .hint()
                .is_some_and(|h| h.contains("xtoolbox upload /tmp/release/Demo.ipa"))
        );
    }

    fn cache_reply(status: u16, headers: &str, body: &str) -> String {
        format!("HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}\r\n{body}")
    }

    fn cache_fixture(
        dir: &Path,
        replies: Vec<String>,
    ) -> (Result<RemoteCachePullReport, XdevError>, Vec<String>) {
        use std::io::{BufRead, BufReader};
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let config = RemoteCacheConfig {
            base_url: Some(format!("http://{addr}")),
            token: Some(RedactedCacheToken::new("private-marker").unwrap()),
            max_entry_bytes: 8,
            ..RemoteCacheConfig::default()
        };
        let key = RemoteCacheKey {
            triple: "ios".into(),
            swift_version: "6".into(),
            fingerprint: "demo".into(),
        };
        let manifest = serde_json::to_string(&RemoteCacheManifest {
            schema_version: 1,
            key: key.clone(),
            archive_bytes: 6,
            archive_sha256: hex_lower(&Sha256::digest(b"abcdef")),
            artifact_name: "demo".into(),
            xdev_version: "1".into(),
        })
        .unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let mut replies = replies.into_iter();
            for stream in listener.incoming().take(16) {
                let mut stream = stream.unwrap();
                let request = BufReader::new(&stream)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                if request.is_empty() {
                    break;
                }
                let reply = replies.next().unwrap_or_else(|| cache_reply(403, "", ""));
                let reply = reply
                    .replace("MANIFEST", &manifest)
                    .replace("PORT", &addr.port().to_string());
                stream.write_all(reply.as_bytes()).unwrap();
                requests.push(request.to_ascii_lowercase());
            }
            requests
        });
        let client = RemoteBinaryCacheClient::new(config, dir.join("cache")).unwrap();
        let result = client.pull(&key, &dir.join("output"));
        drop(TcpStream::connect(addr).unwrap());
        let requests = server.join().unwrap();
        assert!(!format!("{result:?}").contains("private-marker"));
        (result, requests)
    }

    #[test]
    fn cache_pull_retries_manifest_and_resumes_or_restarts_both_files() {
        for last in [
            cache_reply(206, "Content-Range: bytes 3-5/6\r\n", "def"),
            cache_reply(200, "", "abcdef"),
        ] {
            let dir = TempDir::new().unwrap();
            let (result, requests) = cache_fixture(
                dir.path(),
                vec![
                    cache_reply(503, "", ""),
                    cache_reply(200, "", "MANIFEST"),
                    cache_reply(200, "Content-Length: 6\r\n", "abc"),
                    last,
                ],
            );
            assert_eq!(result.unwrap().bytes, 6);
            assert_eq!(requests.len(), 4);
            assert!(
                requests
                    .iter()
                    .all(|req| req.contains("authorization: bearer private-marker"))
            );
            assert!(requests.last().unwrap().contains("range: bytes=3-"));
            for path in ["output", "cache/v1/ios/6/demo.tar.gz"] {
                assert_eq!(fs::read(dir.path().join(path)).unwrap(), b"abcdef");
            }
        }
    }

    #[test]
    fn cache_pull_clears_the_prefix_after_a_rejected_range() {
        let dir = TempDir::new().unwrap();
        let (result, requests) = cache_fixture(
            dir.path(),
            vec![
                cache_reply(200, "", "MANIFEST"),
                cache_reply(200, "Content-Length: 6\r\n", "xyz"),
                cache_reply(416, "", ""),
                cache_reply(200, "", "abcdef"),
            ],
        );
        assert_eq!(result.unwrap().bytes, 6);
        assert_eq!(requests.len(), 4);
        assert!(!requests.last().unwrap().contains("range:"));
        assert_eq!(fs::read(dir.path().join("output")).unwrap(), b"abcdef");
    }

    #[test]
    fn cache_pull_rejects_changed_or_invalid_ranges_without_publishing() {
        for (reply, code) in [
            (
                cache_reply(206, "Content-Range: bytes 3-5/6\r\n", "xyz"),
                ErrorCode::InvalidManifest,
            ),
            (
                cache_reply(206, "Content-Range: bytes 2-4/5\r\n", "def"),
                ErrorCode::InvalidManifest,
            ),
            (
                cache_reply(200, "", "123456789"),
                ErrorCode::ManifestTooLarge,
            ),
        ] {
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join("output"), b"old").unwrap();
            let (result, requests) = cache_fixture(
                dir.path(),
                vec![
                    cache_reply(200, "", "MANIFEST"),
                    cache_reply(200, "Content-Length: 6\r\n", "abc"),
                    reply,
                ],
            );
            assert_eq!(result.unwrap_err().code(), code);
            assert_eq!(requests.len(), 3);
            assert_eq!(fs::read(dir.path().join("output")).unwrap(), b"old");
            assert!(!dir.path().join("cache/v1/ios/6/demo.tar.gz").exists());
        }
    }

    #[test]
    fn cache_pull_never_retries_denials_or_forwards_credentials_to_redirects() {
        for status in [401, 403, 404, 302] {
            for archive in [false, true] {
                let dir = TempDir::new().unwrap();
                let mut replies = Vec::new();
                if archive {
                    replies.push(cache_reply(200, "", "MANIFEST"));
                }
                replies.push(cache_reply(
                    status,
                    "Location: http://localhost:PORT/other\r\n",
                    "",
                ));
                let (result, requests) = cache_fixture(dir.path(), replies);
                assert_eq!(requests.len(), 1 + usize::from(archive));
                if status == 404 && !archive {
                    assert!(!result.unwrap().hit);
                } else {
                    assert_eq!(result.unwrap_err().code(), ErrorCode::IoError);
                }
            }
        }
    }

    #[test]
    fn remote_cache_get_gives_up_on_silence_but_not_on_a_slow_body() {
        let limit = Duration::from_millis(400);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let dir = TempDir::new().unwrap();
        let config = RemoteCacheConfig {
            base_url: Some(base.clone()),
            token: None,
            offline: false,
            max_entry_bytes: REMOTE_CACHE_BYTES_MAX,
        };
        let mut client = RemoteBinaryCacheClient::new(config, dir.path().to_path_buf()).unwrap();
        client.response_timeout = limit;
        client.agent = ureq::Agent::config_builder()
            .timeout_recv_body(Some(limit))
            .build()
            .into();

        let server = std::thread::spawn(move || {
            // First request: no answer until the client closes the connection.
            let (mut silent, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            silent.read_to_end(&mut request).unwrap();
            assert!(request.starts_with(b"GET /silent "));
            // Second request: a steady body that takes almost twice the limit in total.
            let (mut slow, _) = listener.accept().unwrap();
            slow.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n")
                .unwrap();
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(150));
                slow.write_all(b"x").unwrap();
            }
        });
        assert!(client.get(&format!("{base}/silent")).call().is_err());
        let response = client.get(&format!("{base}/slow")).call().unwrap();
        assert_eq!(response.into_body().read_to_string().unwrap(), "xxxxx");
        server.join().unwrap();
    }
}
