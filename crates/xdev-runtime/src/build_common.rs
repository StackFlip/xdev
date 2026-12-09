//! Shared Linux/macOS build helpers, cache-dir resolution, and explicit `xtool` runners.
//!
//! Eliminates duplication across the Expo, bare React Native, NitroUI, and `--binary` execution
//! paths without touching ambient `std::env` globals.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use plist::Value;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{BuildConfiguration, DeviceSelector, HostPlatform, RunIosOptions};

use crate::artifacts::ArtifactFetchPolicy;
use crate::dev_client::inspect_dev_client_ipa;
use crate::toolchain::{EnvSnapshot, ToolchainProbe, child_stderr_stdio};

/// Number of attempts for transient USB `xtool install` calls.
const INSTALL_RETRIES_MAX: u32 = 2;

/// Resolves the project's isolated build directory (`XDEV_BUILD_DIR` or `<project_dir>/.xdev/build`).
#[must_use]
pub fn resolve_build_root(project_dir: &Path, env: &EnvSnapshot) -> PathBuf {
    env.xdev_build_dir
        .clone()
        .unwrap_or_else(|| project_dir.join(".xdev/build"))
}

/// Resolves the shared cross-project download/extraction cache directory.
///
/// Precedence:
/// 1. `XDEV_CACHE_DIR`
/// 2. `XTOOLBOX_CACHE_DIR/xdev`
/// 3. `XDG_CACHE_HOME/xdev`
/// 4. `XTOOLBOX_HOME/cache/xdev`
/// 5. `HOME/.cache/xdev`
/// 6. `<build_root>/cache`
#[must_use]
pub fn resolve_shared_cache_dir(env: &EnvSnapshot, build_root: &Path) -> PathBuf {
    if let Some(explicit) = &env.xdev_cache_dir {
        return explicit.clone();
    }
    if let Some(xtb_cache) = &env.xtoolbox_cache_dir {
        return xtb_cache.join("xdev");
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        return xdg_cache.join("xdev");
    }
    if let Some(xtb) = &env.xtoolbox_home {
        return xtb.join("cache/xdev");
    }
    if let Some(home) = &env.home {
        return home.join(".cache/xdev");
    }
    build_root.join("cache")
}

/// Returns the shared extracted XCFramework directory beneath [`resolve_shared_cache_dir`].
#[must_use]
pub fn resolve_shared_frameworks_dir(env: &EnvSnapshot, build_root: &Path) -> PathBuf {
    resolve_shared_cache_dir(env, build_root).join("frameworks")
}

/// Constructs an [`ArtifactFetchPolicy`] from the explicit [`EnvSnapshot`].
#[must_use]
pub fn artifact_fetch_policy(env: &EnvSnapshot) -> ArtifactFetchPolicy {
    ArtifactFetchPolicy {
        maven_base_url: env.xdev_maven_base_url.clone(),
        offline: env.xdev_offline,
    }
}

/// Prepends `swift_bin`'s parent directory onto `existing_path` for `xtool` subprocesses.
#[must_use]
pub fn prepend_swift_path(swift_bin: &Path, existing_path: &str) -> String {
    let dir = swift_bin.parent().unwrap_or(swift_bin);
    if existing_path.is_empty() {
        dir.display().to_string()
    } else {
        format!("{}:{existing_path}", dir.display())
    }
}

/// Returns `xtool`'s `--configuration` CLI value for `config`.
#[must_use]
pub const fn xtool_configuration_flag(config: BuildConfiguration) -> &'static str {
    match config {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    }
}

/// Runs `program` forwarding stdout to parent stderr and failing on non-zero exit status.
///
/// # Errors
///
/// Returns [`XdevError`] when spawning fails or the child exits non-zero.
pub fn run_checked_cmd(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> Result<(), XdevError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(child_stderr_stdio())
        .stderr(Stdio::inherit());
    for (key, val) in extra_env {
        cmd.env(key, val);
    }
    let status = cmd.status().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed running {}: {err}", program.display()),
        )
    })?;
    if !status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("{} exited with status {status}", program.display()),
        ));
    }
    Ok(())
}

/// Captures raw stdout bytes from `program`, returning an error on spawn failure or non-zero exit.
///
/// # Errors
///
/// Returns [`XdevError`] if the subprocess fails.
pub fn capture_checked_cmd(
    program: &Path,
    args: &[&str],
    cwd: &Path,
) -> Result<Vec<u8>, XdevError> {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed running {}: {err}", program.display()),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("{} failed: {}", program.display(), stderr.trim()),
        ));
    }
    Ok(output.stdout)
}

/// Runs `xtool dev build --configuration <debug|release> --sign` inside `pkg_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] if compilation, linking, or signing fails.
pub fn run_xtool_build_signed(
    xtool_bin: &Path,
    pkg_dir: &Path,
    swift_path: &str,
    config: BuildConfiguration,
) -> Result<(), XdevError> {
    let cfg = xtool_configuration_flag(config);
    run_checked_cmd(
        xtool_bin,
        &["dev", "build", "--configuration", cfg, "--sign"],
        pkg_dir,
        &[("PATH", swift_path)],
    )
}

/// Runs `xtool dev run --configuration <cfg>` inside `pkg_dir` with bounded retries.
///
/// # Errors
///
/// Returns [`XdevError`] if simulator deployment is requested on Linux or `xtool dev run` fails.
pub fn run_xtool_dev_run(
    xtool_bin: &Path,
    pkg_dir: &Path,
    config: BuildConfiguration,
    device: &DeviceSelector,
    swift_path: &str,
) -> Result<(), XdevError> {
    let cfg = xtool_configuration_flag(config);
    let mut args = vec!["dev", "run", "--configuration", cfg];
    let udid_buf;
    match device {
        DeviceSelector::Named(udid) => {
            udid_buf = udid.clone();
            args.push("--udid");
            args.push(&udid_buf);
        }
        DeviceSelector::Auto => {}
        DeviceSelector::GenericBuildOnly => return Ok(()),
    }

    let mut last_err = None;
    for _ in 0..INSTALL_RETRIES_MAX {
        match run_checked_cmd(xtool_bin, &args, pkg_dir, &[("PATH", swift_path)]) {
            Ok(()) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| XdevError::new(ErrorCode::IoError, "xtool dev run failed")))
}

/// Runs `xtool dev build --configuration <debug|release>` inside `pkg_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] if compilation or linking fails.
pub fn run_xtool_build(
    xtool_bin: &Path,
    pkg_dir: &Path,
    swift_path: &str,
    config: BuildConfiguration,
) -> Result<(), XdevError> {
    let cfg = xtool_configuration_flag(config);
    run_checked_cmd(
        xtool_bin,
        &["dev", "build", "--configuration", cfg],
        pkg_dir,
        &[("PATH", swift_path)],
    )
}

/// Installs an `.app` bundle or `.ipa` archive onto the selected device via `xtool install`.
///
/// # Errors
///
/// Returns [`XdevError`] if installation fails.
pub fn run_xtool_install(
    xtool_bin: &Path,
    artifact_path: &Path,
    device: &DeviceSelector,
    swift_path: &str,
) -> Result<(), XdevError> {
    let art_str = artifact_path.to_string_lossy().into_owned();
    let cwd = artifact_path.parent().unwrap_or_else(|| Path::new("."));
    let mut args = vec!["install"];
    let udid_buf;
    match device {
        DeviceSelector::Named(udid) => {
            udid_buf = udid.clone();
            args.push("--udid");
            args.push(&udid_buf);
        }
        DeviceSelector::Auto => {}
        DeviceSelector::GenericBuildOnly => return Ok(()),
    }
    args.push(&art_str);
    run_checked_cmd(xtool_bin, &args, cwd, &[("PATH", swift_path)])
}

/// Launches `bundle_identifier` on the selected device via `xtool launch`.
///
/// # Errors
///
/// Returns [`XdevError`] if `xtool launch` fails.
pub fn run_xtool_launch(
    xtool_bin: &Path,
    bundle_identifier: &str,
    device: &DeviceSelector,
    swift_path: &str,
    extra_args: &[&str],
) -> Result<(), XdevError> {
    let mut args = vec!["launch"];
    let udid_buf;
    match device {
        DeviceSelector::Named(udid) => {
            udid_buf = udid.clone();
            args.push("--udid");
            args.push(&udid_buf);
        }
        DeviceSelector::Auto | DeviceSelector::GenericBuildOnly => {}
    }
    if !extra_args.is_empty() {
        args.push("--");
    }
    args.push(bundle_identifier);
    args.extend(extra_args.iter().copied());
    run_checked_cmd(xtool_bin, &args, Path::new("."), &[("PATH", swift_path)])
}

/// Installs an `.app` or `.ipa` (with bounded retry) and launches `bundle_identifier`.
///
/// # Errors
///
/// Returns [`XdevError`] if installation or launch fails.
pub fn install_and_launch_app(
    xtool_bin: &Path,
    artifact_path: &Path,
    bundle_identifier: &str,
    device: &DeviceSelector,
    swift_path: &str,
    launch_args: &[&str],
) -> Result<(), XdevError> {
    let mut last_err = None;
    for _ in 0..INSTALL_RETRIES_MAX {
        match run_xtool_install(xtool_bin, artifact_path, device, swift_path) {
            Ok(()) => {
                return run_xtool_launch(
                    xtool_bin,
                    bundle_identifier,
                    device,
                    swift_path,
                    launch_args,
                );
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| XdevError::new(ErrorCode::IoError, "xtool install failed")))
}

/// Installs and launches a prebuilt `--binary` (`.app` directory or `.ipa` archive).
///
/// # Errors
///
/// Returns [`XdevError`] if the binary is invalid or `xtool` fails.
pub fn install_prebuilt_binary(
    binary_path: &Path,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(String, String), XdevError> {
    let xtool_bin = probe.xtool_bin.as_deref().ok_or_else(|| {
        XdevError::new(ErrorCode::ProjectNotFound, "xtool not found")
            .with_hint("install xtool >= 1.24.0")
    })?;
    let swift_path = probe.swift_bin.as_deref().map_or_else(
        || env.path.clone(),
        |bin| prepend_swift_path(bin, &env.path),
    );

    let (app_name, bundle_id) = read_prebuilt_bundle_metadata(binary_path)?;
    install_and_launch_app(
        xtool_bin,
        binary_path,
        &bundle_id,
        &options.device,
        &swift_path,
        &[],
    )?;
    Ok((app_name, bundle_id))
}

fn read_prebuilt_bundle_metadata(binary_path: &Path) -> Result<(String, String), XdevError> {
    if binary_path.is_dir() && binary_path.extension().and_then(OsStr::to_str) == Some("app") {
        let plist_path = binary_path.join("Info.plist");
        let doc = Value::from_file(&plist_path).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed parsing {}: {err}", plist_path.display()),
            )
        })?;
        let dict = doc.as_dictionary().ok_or_else(|| {
            XdevError::new(ErrorCode::InvalidManifest, "Info.plist is not a dictionary")
        })?;
        let bundle_id = dict
            .get("CFBundleIdentifier")
            .and_then(Value::as_string)
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidManifest,
                    "Info.plist missing CFBundleIdentifier",
                )
            })?
            .to_owned();
        let name = dict
            .get("CFBundleExecutable")
            .and_then(Value::as_string)
            .map(str::to_owned)
            .or_else(|| {
                binary_path
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "App".to_owned());
        return Ok((name, bundle_id));
    }

    if binary_path.is_file() {
        let info = inspect_dev_client_ipa(binary_path)?;
        return Ok((info.executable_name, info.bundle_identifier));
    }

    Err(XdevError::new(
        ErrorCode::InvalidArgument,
        format!(
            "--binary must point to a .app directory or .ipa file: {}",
            binary_path.display()
        ),
    ))
}

/// Copies an entire `.app` bundle directory cleanly to `dst_app`.
///
/// # Errors
///
/// Returns [`XdevError`] if reading or copying files fails.
pub fn copy_app_bundle_to(src_app: &Path, dst_app: &Path) -> Result<(), XdevError> {
    if !src_app.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("app bundle missing: {}", src_app.display()),
        ));
    }
    if fs::canonicalize(src_app).ok() == fs::canonicalize(dst_app).ok() && dst_app.exists() {
        return Ok(());
    }
    if dst_app.exists() {
        fs::remove_dir_all(dst_app).map_err(|err| XdevError::io(dst_app, &err))?;
    }
    copy_dir_recursive(src_app, dst_app)
}

/// Recursively copies `src_dir` to `dst_dir` (preserving symlinks on Unix).
///
/// # Errors
///
/// Returns [`XdevError`] on filesystem copy failure.
pub fn copy_dir_recursive(src_dir: &Path, dst_dir: &Path) -> Result<(), XdevError> {
    fs::create_dir_all(dst_dir).map_err(|err| XdevError::io(dst_dir, &err))?;
    let entries = fs::read_dir(src_dir).map_err(|err| XdevError::io(src_dir, &err))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(src_dir, &err))?;
        let src_path = entry.path();
        let dst_path = dst_dir.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).map_err(|err| XdevError::io(&src_path, &err))?;
        if meta.file_type().is_symlink() {
            copy_symlink_entry(&src_path, &dst_path)?;
        } else if meta.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|err| XdevError::io(&dst_path, &err))?;
        }
    }
    Ok(())
}

fn copy_symlink_entry(src_path: &Path, dst_path: &Path) -> Result<(), XdevError> {
    #[cfg(unix)]
    {
        let target = fs::read_link(src_path).map_err(|err| XdevError::io(src_path, &err))?;
        std::os::unix::fs::symlink(&target, dst_path).map_err(|err| XdevError::io(dst_path, &err))
    }
    #[cfg(not(unix))]
    {
        fs::copy(src_path, dst_path).map_err(|err| XdevError::io(dst_path, &err))?;
        Ok(())
    }
}

/// Returns `true` when `binary` matches a Linux iOS-device execution context cleanly.
#[must_use]
pub const fn supports_linux_device_install(host: HostPlatform, device: &DeviceSelector) -> bool {
    matches!(host, HostPlatform::Linux) && !matches!(device, DeviceSelector::GenericBuildOnly)
}
