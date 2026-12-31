//! End-to-end Stage 1 Linux Expo build, Mach-O Link Verification Gates, and USB install runner.
//!
//! Orchestrates `expo prebuild`, `expo-modules-autolinking`, React Native codegen, SDK 58+ Linux
//! `@ExpoModule` scanning, Maven XCFramework fetching, `ExpoModulesJSI` cross-build + ABI gate,
//! isolated Header Overlays (`SafeOutputRoot`), `xtool dev build`, pure-Rust Mach-O `@rpath` +
//! Fabric verification, and optional `xtool dev run` USB installation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use sha2::{Digest, Sha256};

use xdev_core::autolinking::{
    EXPO_LINUX_PROVIDER_SCRIPT, ExpoAutolinkingManifest, RnAutolinkingManifest,
    parse_expo_autolinking, parse_rn_autolinking,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, FingerprintContext, NativeBuildCache, compute_native_fingerprint,
};
use xdev_core::macho::{
    ExpoJsiAbiReport, FabricAuditReport, RpathAuditReport, verify_expo_jsi_abi,
    verify_fabric_components,
};
use xdev_core::model::{
    BuildConfiguration, BundlerPolicy, OutputFormat, ProjectKind, RunIosOptions,
};
use xdev_core::overlay::{
    ReactHeaderLayout, SafeOutputRoot, XtoolYmlManifest, clean_swiftinterface,
    prepare_react_header_bridge_with_rn_root, relative_path,
    render_app_package_swift_with_extensions, render_xtool_yml_manifest,
    transform_expo_jsi_java_script_error,
};
use xdev_core::plist_util::{build_bundle_info_plist, build_xcframework_info_plist_for_slice};

use crate::app_intents::stage_app_intents_metadata;
use crate::artifacts::{
    extract_tar_gz_safely_with_progress, fetch_maven_artifact_set_with_progress,
    maven_artifact_urls_with_base, resolve_hermes_version, resolve_maven_base_url,
};
use crate::build_cache::{BuildCacheSlot, lookup_build, wants_install};
pub use crate::build_common::should_embed_js_bundle;
use crate::build_common::{
    BeforeLaunchHook, BuildPhaseTimings, LinuxBuildTarget, SimInstallTarget, SimLaunchOutcome,
    artifact_fetch_policy, cache_app_path, cache_matches_live_metro_policy, cache_matches_target,
    can_reuse_codegen, capture_checked_cmd, configured_subdir, copy_app_bundle_to,
    copy_root_swift_if_needed, discover_configured_target, emit_build_phase,
    ensure_build_nofile_limit, finalize_app_bundle_info_plist, has_binary_info_plist,
    has_xcbuilddata_dir, install_and_launch_app_in_context, install_and_launch_on_simulator,
    invalidate_stale_xcbuilddata, live_metro_default_url, lock_build, prepare_simulator_app_bundle,
    prepend_swift_path, record_xcbuilddata_stamp, reset_generated, resolve_build_root,
    resolve_cache_base, resolve_default_packager_host_for_target, resolve_excluded_expo_modules,
    resolve_node_package_root, resolve_shared_cache_dir, resolve_shared_frameworks_dir,
    run_checked_cmd, run_checked_cmd_with_progress, run_xtool_build_for_triple_with_output,
    verify_rpath_for_target, write_app_package_swift_and_invalidate_resolved,
    xtool_configuration_flag,
};
use crate::codegen_cache::{
    CodegenCacheRecord, CodegenStampInput, CodegenTargetKind, compute_codegen_input_stamp,
    reset_codegen, store_codegen_cache, try_load_valid_codegen_cache,
};
use crate::darwin_tools::{
    build_swift_tool_path_cached, prepare_darwin_platform_overlay_for_build,
};
use crate::expo_dev_launcher_autoconnect::{cache_matches_autoconnect, stage_modules_provider};
use crate::expo_extension_plist::c99_identifier;
use crate::expo_extensions::{
    ExtensionContext, PackageModules, PodfileRemoteDeps, app_groups, cache_matches_extensions,
    deduplicate_extension_frameworks, embed_staged_entitlements, stage_app_extensions,
};
use crate::expo_resources::{ResourceStageRequest, stage_expo_app_resources};
use crate::expo_targets::{
    BuildContext, CoreFrameworkPaths, GeneratedTargetSet, PodAliasDiscoveryContext,
    append_staged_pod_resource_bundles, collect_header_dirs, deduplicate_remote_package_clauses,
    discover_podspec_target_aliases, locate_package_root, prepare_codegen_targets,
    prepare_expo_bootstrap_targets, prepare_expo_module_targets, prepare_rn_library_targets,
    propagate_swift_bridge_flags, release_swift_flags,
};
use crate::hermes::{BundleOutput, export_and_compile};
use crate::metro::{MetroReadinessInfo, inspect_metro_readiness};
use crate::swift_stamp::compute_xcbuilddata_stamp;
use crate::toolchain::{DarwinSdkInfo, EnvSnapshot, ToolchainProbe};
use crate::xtool_install::XtoolInstallContext;
use crate::xtool_preflight::resolve_checked_build_target;

/// Structured report emitted after a Stage 1 Linux Expo build (and optional USB install).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LinuxExpoBuildReport {
    /// Target iOS application name (for example `Harbour`).
    pub app_name: String,
    /// Target iOS bundle identifier.
    pub bundle_identifier: String,
    /// Path to the built `.app` bundle.
    pub app_bundle_path: PathBuf,
    /// Deterministic Native Fingerprint SHA-256 hex digest.
    pub fingerprint: String,
    /// True when the cached native `.app` was reused without running SwiftPM.
    pub cache_hit: bool,
    /// Verified `@rpath` Link Verification Gate report.
    pub rpath_audit: RpathAuditReport,
    /// Verified Fabric component class Link Verification Gate report.
    pub fabric_audit: Option<FabricAuditReport>,
    /// Verified `ExpoModulesCore` -> `ExpoModulesJSI` ABI report.
    pub expo_jsi_abi: Option<ExpoJsiAbiReport>,
    /// Target triple built for this app (`arm64-apple-ios` or simulator slice).
    pub target_triple: String,
    /// True when compiled and signed for an iOS Simulator target.
    pub simulator: bool,
    /// Simulator device UDID when installed onto a simulator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulator_udid: Option<String>,
    /// Simulator device name when installed onto a simulator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulator_name: Option<String>,
    /// Launched simulator process ID when booted/launched via `simctl`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulator_pid: Option<u32>,
    /// Whether the app was signed and installed onto a USB or simulator device.
    pub installed: bool,
    /// Metro dev-server readiness surfaced in `--json` reports.
    #[serde(flatten)]
    pub metro: MetroReadinessInfo,
}

#[derive(Clone, Copy)]
struct ExpoToolchain<'a> {
    swift_bin: &'a Path,
    swift_cpp_inc: &'a Path,
    xtool_bin: &'a Path,
    node_bin: &'a Path,
    ruby_bin: Option<&'a Path>,
    sdk: &'a DarwinSdkInfo,
    xtool_version: Option<&'a str>,
}

impl<'a> ExpoToolchain<'a> {
    const fn installer(
        &self,
        swift_path: &'a str,
        build_root: &'a Path,
        env: &'a EnvSnapshot,
    ) -> XtoolInstallContext<'a> {
        XtoolInstallContext::new(self.xtool_bin, swift_path, env)
            .with_build_root(build_root)
            .with_xtool_version(self.xtool_version)
    }
}

/// Runs the Stage 1 Linux Expo native build pipeline inside `<project_dir>/.xdev/build`.
///
/// # Errors
///
/// Returns [`XdevError`] if toolchain prerequisites are missing, any build step fails, or a
/// pure-Rust Link Verification Gate detects a missing `@rpath` library or Fabric component.
pub fn run_linux_expo_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<LinuxExpoBuildReport, XdevError> {
    run_linux_expo_build_with_hook(options, probe, env, None)
}

fn build_expo_toolchain(probe: &ToolchainProbe) -> Result<ExpoToolchain<'_>, XdevError> {
    let (swift_bin, swift_cpp_inc, xtool_bin, node_bin, sdk) = require_linux_toolchain(probe)?;
    Ok(ExpoToolchain {
        swift_bin,
        swift_cpp_inc,
        xtool_bin,
        node_bin,
        ruby_bin: probe.ruby_bin.as_deref(),
        sdk,
        xtool_version: probe.xtool_version.as_deref(),
    })
}

/// Runs the Stage 1 Linux Expo native build pipeline and invokes `before_launch` after
/// installation completes and strictly before launching the app.
///
/// # Errors
///
/// Returns [`XdevError`] if toolchain prerequisites are missing, `before_launch` fails, any build
/// step fails, or a pure-Rust Link Verification Gate detects a missing library/component.
pub fn run_linux_expo_build_with_hook(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let mut timings = BuildPhaseTimings::new();
    let tc = build_expo_toolchain(probe)?;
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    let (build_root, cache_dir, frameworks_dir, fp_cache_path) =
        open_expo_build_dirs(&options.project_dir, env)?;
    let (expo_root, rn_root, autolinking_root) =
        resolve_expo_and_rn_roots(tc.node_bin, &options.project_dir)?;
    let t_prebuild = Instant::now();
    ensure_ios_prebuild(tc.node_bin, &options.project_dir, &expo_root)?;
    timings.codegen = timings.codegen.saturating_add(t_prebuild.elapsed());

    let excludes = resolve_excluded_expo_modules(options.configuration, options.bundler, env);
    let packager_host = resolve_default_packager_host_for_target(
        options.configuration,
        options.bundler,
        target,
        env,
    );
    let _lock = lock_build(&build_root)?;
    let mut fp_cache = NativeBuildCache::load_or_empty(&fp_cache_path)?;
    let found = lookup_build(
        options,
        &fp_cache,
        build_root.path(),
        tc.xtool_version,
        &|xtool_version| {
            let host = packager_host.clone();
            compute_expo_fingerprint(options, probe, target, &excludes, host, xtool_version)
        },
        &|hit| {
            let sdk = Some(tc.sdk.sdk_version.as_str());
            let host = packager_host.as_deref();
            expo_cache_matches(hit, build_root.path(), options, target, host, sdk)
        },
    )?;
    if let Some(hit) = &found.hit {
        return finish_cached_expo_build(
            options,
            hit,
            target,
            sim_install.as_ref(),
            tc,
            build_root.path(),
            env,
            before_launch,
            &mut timings,
        );
    }

    target.emit_linker_note(options.output_format, &mut std::io::stderr());
    build_and_record_expo_app(
        options,
        env,
        &build_root,
        &cache_dir,
        &frameworks_dir,
        BuildCacheSlot {
            cache: &mut fp_cache,
            cache_path: &fp_cache_path,
            fingerprint: &found.fingerprint,
        },
        &expo_root,
        &rn_root,
        autolinking_root.as_deref(),
        tc,
        target,
        sim_install.as_ref(),
        packager_host.as_deref(),
        before_launch,
        &mut timings,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs cached Expo bundle install/launch and records package timing"
)]
fn finish_cached_expo_build(
    options: &RunIosOptions,
    hit: &CachedBuildEntry,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    tc: ExpoToolchain<'_>,
    build_dir: &Path,
    env: &EnvSnapshot,
    before_launch: Option<BeforeLaunchHook<'_>>,
    timings: &mut BuildPhaseTimings,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let t_pkg = Instant::now();
    let report = reuse_cached_expo_build(
        options,
        hit,
        target,
        sim_install,
        tc,
        build_dir,
        env,
        before_launch,
    )?;
    timings.package = t_pkg.elapsed();
    timings.emit_if_human(options.output_format);
    Ok(report)
}

#[expect(
    clippy::too_many_arguments,
    reason = "fetches Maven and prepares ExpoCore XCFrameworks cleanly"
)]
fn fetch_and_prepare_expo_frameworks(
    build_root: &SafeOutputRoot,
    cache_dir: &Path,
    frameworks_dir: &Path,
    expo_root: &Path,
    rn_root: &Path,
    rn_version: &str,
    rn_minor: &str,
    hermes_version: &str,
    tc: ExpoToolchain<'_>,
    options: &RunIosOptions,
    target: LinuxBuildTarget,
    env: &EnvSnapshot,
) -> Result<
    (
        CoreFrameworkPaths,
        xdev_core::overlay::ReactHeaderBridge,
        Option<ExpoJsiAbiReport>,
    ),
    XdevError,
> {
    let base_fw = fetch_maven_core_frameworks(
        rn_version,
        hermes_version,
        cache_dir,
        frameworks_dir,
        options.configuration,
        options.output_format,
        env,
    )?;
    let header_bridge =
        prepare_react_header_bridge_with_rn_root(build_root, &base_fw.react, Some(rn_root))?;
    let expo_core = build_and_verify_expo_core(
        build_root,
        frameworks_dir,
        expo_root,
        rn_root,
        rn_version,
        rn_minor,
        &base_fw,
        &header_bridge,
        tc,
        options.configuration,
        options.output_format,
        target,
        env,
    )?;
    let jsi_abi = expo_core.jsi_abi;
    let core_frameworks = CoreFrameworkPaths {
        expo_jsi: expo_core.jsi_xcfw,
        expo_core: expo_core.core_xcfw,
        expo_worklets: expo_core.worklets_xcfw,
        ..base_fw
    };
    Ok((core_frameworks, header_bridge, jsi_abi))
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinates JS codegen, Maven fetch, ExpoModulesJSI cross-build, and app assembly"
)]
fn build_and_record_expo_app(
    options: &RunIosOptions,
    env: &EnvSnapshot,
    build_root: &SafeOutputRoot,
    cache_dir: &Path,
    frameworks_dir: &Path,
    slot: BuildCacheSlot<'_>,
    expo_root: &Path,
    rn_root: &Path,
    autolinking_root: Option<&Path>,
    tc: ExpoToolchain<'_>,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    packager_host: Option<&str>,
    before_launch: Option<BeforeLaunchHook<'_>>,
    timings: &mut BuildPhaseTimings,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let rn_version = read_package_version(rn_root)?;
    let rn_minor = rn_version.split('.').nth(1).unwrap_or("0").to_owned();
    let hermes_version = resolve_hermes_version(rn_root)?;
    let embed_js_bundle = should_embed_js_bundle(options, target);
    let t_codegen = Instant::now();
    let js_stage = prepare_js_and_codegen(
        tc.node_bin,
        build_root,
        expo_root,
        rn_root,
        options,
        embed_js_bundle,
        env,
    )?;
    timings.codegen = timings.codegen.saturating_add(t_codegen.elapsed());

    let t_artifacts = Instant::now();
    let (core_frameworks, header_bridge, jsi_abi) = fetch_and_prepare_expo_frameworks(
        build_root,
        cache_dir,
        frameworks_dir,
        expo_root,
        rn_root,
        &rn_version,
        &rn_minor,
        &hermes_version,
        tc,
        options,
        target,
        env,
    )?;
    timings.artifacts = t_artifacts.elapsed();

    let report = assemble_and_compile_app(
        options,
        build_root,
        frameworks_dir,
        &js_stage,
        expo_root,
        autolinking_root,
        &core_frameworks,
        &header_bridge,
        tc,
        &rn_minor,
        target,
        sim_install,
        slot,
        packager_host,
        jsi_abi,
        before_launch,
        env,
        timings,
    )?;
    timings.emit_if_human(options.output_format);
    Ok(report)
}

fn open_expo_build_dirs(
    project_dir: &Path,
    env: &EnvSnapshot,
) -> Result<(SafeOutputRoot, PathBuf, PathBuf, PathBuf), XdevError> {
    let build_dir = resolve_build_root(project_dir, env);
    let build_root = SafeOutputRoot::open_or_create(&build_dir)?;
    let cache_dir = resolve_shared_cache_dir(env, build_root.path());
    let frameworks_dir = resolve_shared_frameworks_dir(env, build_root.path());
    let fp_cache_path = build_root.path().join("fingerprint-cache.json");
    Ok((build_root, cache_dir, frameworks_dir, fp_cache_path))
}

fn compute_expo_fingerprint(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    target: LinuxBuildTarget,
    excludes: &[String],
    packager_host: Option<String>,
    xtool_version: Option<&str>,
) -> Result<String, XdevError> {
    let ctx = FingerprintContext {
        kind: ProjectKind::Expo,
        configuration: options.configuration,
        target_triple: target.is_simulator().then(|| target.triple().to_owned()),
        scheme: options.scheme.clone(),
        metro_port: Some(options.port),
        packager_host,
        bundler_policy: Some(options.bundler),
        swift_version: probe.swift_version.clone(),
        darwin_sdk_version: probe.darwin_sdk.as_ref().map(|s| s.sdk_version.clone()),
        xdev_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        xtool_version: xtool_version.map(str::to_owned),
        excluded_modules: excludes.to_vec(),
        extra_native_dirs: Vec::new(),
    };
    Ok(compute_native_fingerprint(&options.project_dir, &ctx)?.sha256)
}

fn expo_cache_matches(
    hit: &CachedBuildEntry,
    build_dir: &Path,
    options: &RunIosOptions,
    target: LinuxBuildTarget,
    packager_host: Option<&str>,
    expected_sdk_version: Option<&str>,
) -> bool {
    let embed_js = should_embed_js_bundle(options, target);
    let default_url = live_metro_default_url(options, target, packager_host);
    cache_matches_target(hit, build_dir, target, expected_sdk_version, true)
        && has_binary_info_plist(&hit.app_bundle_path)
        && cache_matches_live_metro_policy(&hit.app_bundle_path, embed_js, default_url.as_deref())
        && cache_matches_autoconnect(
            &hit.app_bundle_path,
            build_dir,
            options.configuration,
            embed_js,
        )
        && cache_matches_extensions(&options.project_dir, &hit.app_bundle_path)
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies, signs/strips cached .app bundle, and invokes install+launch flow"
)]
fn reuse_cached_expo_build(
    options: &RunIosOptions,
    hit: &CachedBuildEntry,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    tc: ExpoToolchain<'_>,
    build_dir: &Path,
    env: &EnvSnapshot,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let short_fp = hit.fingerprint.get(..8).unwrap_or(&hit.fingerprint);
    emit_build_phase(
        options.output_format,
        &format!("Reusing cached Expo build {} ({short_fp})", hit.app_name),
    );
    if target.is_simulator() {
        prepare_simulator_app_bundle(
            &hit.app_bundle_path,
            &hit.app_name,
            target,
            !should_embed_js_bundle(options, target),
        )?;
    }
    let rpath_audit = verify_rpath_for_target(&hit.app_bundle_path, &hit.app_name, target)?;
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&hit.app_bundle_path, out_path)?;
    }
    let should_install = wants_install(options);
    let swift_path = prepend_swift_path(tc.swift_bin, &env.path);
    let installer = tc
        .installer(&swift_path, build_dir, env)
        .with_cached_build(&hit.fingerprint, options);
    let packager_host = resolve_default_packager_host_for_target(
        options.configuration,
        options.bundler,
        target,
        env,
    );
    let default_launcher_url = live_metro_default_url(options, target, packager_host.as_deref());
    let sim_out = install_expo_artifact(
        target,
        sim_install,
        should_install,
        &installer,
        &hit.app_bundle_path,
        &hit.bundle_identifier,
        options,
        default_launcher_url.as_deref(),
        before_launch,
    )?;
    Ok(LinuxExpoBuildReport {
        app_name: hit.app_name.clone(),
        bundle_identifier: hit.bundle_identifier.clone(),
        app_bundle_path: hit.app_bundle_path.clone(),
        fingerprint: hit.fingerprint.clone(),
        cache_hit: true,
        rpath_audit,
        fabric_audit: None,
        expo_jsi_abi: None,
        target_triple: target.triple().to_owned(),
        simulator: target.is_simulator(),
        simulator_udid: sim_out.udid,
        simulator_name: sim_out.name,
        simulator_pid: sim_out.pid,
        installed: should_install,
        metro: inspect_metro_readiness(
            options,
            should_embed_js_bundle(options, target),
            should_install,
        ),
    })
}

struct PreparedJsAndCodegen {
    expo_manifest: ExpoAutolinkingManifest,
    rn_manifest: RnAutolinkingManifest,
    codegen_dir: PathBuf,
    js_bundle_path: PathBuf,
    bundle_assets_dir: PathBuf,
    js_entry_path: Option<PathBuf>,
}

fn run_fresh_expo_codegen(
    node_bin: &Path,
    build_root: &SafeOutputRoot,
    codegen_dir: &Path,
    input: &CodegenStampInput<'_>,
    stamp: &str,
) -> Result<
    (
        ExpoAutolinkingManifest,
        RnAutolinkingManifest,
        Option<PathBuf>,
    ),
    XdevError,
> {
    let expo_root = input
        .expo_root
        .ok_or_else(|| XdevError::new(ErrorCode::ProjectNotFound, "expo package root missing"))?;
    let project_dir = input.project_dir;
    let excludes = input.excludes;
    let (expo_manifest, (rn_manifest, rn_manifest_raw)) = std::thread::scope(|scope| {
        let expo_handle = scope
            .spawn(|| run_expo_autolinking_resolve(node_bin, project_dir, expo_root, excludes));
        let rn_handle = scope.spawn(|| run_rn_autolinking_config(node_bin, project_dir, expo_root));
        let expo_res = expo_handle.join().unwrap_or_else(|_| {
            Err(XdevError::new(
                ErrorCode::IoError,
                "expo autolinking thread panicked",
            ))
        })?;
        let rn_res = rn_handle.join().unwrap_or_else(|_| {
            Err(XdevError::new(
                ErrorCode::IoError,
                "react-native autolinking thread panicked",
            ))
        })?;
        Ok::<_, XdevError>((expo_res, rn_res))
    })?;

    reset_codegen(build_root)?;
    run_rn_codegen(
        node_bin,
        project_dir,
        input.rn_root,
        codegen_dir,
        &rn_manifest_raw,
    )?;
    run_linux_expo_provider_gen(node_bin, project_dir, codegen_dir, &expo_manifest)?;
    let js_entry_path = resolve_js_entry_file(node_bin, project_dir);
    let record = CodegenCacheRecord::new(
        CodegenTargetKind::Expo,
        stamp.to_owned(),
        rn_manifest.clone(),
        Some(expo_manifest.clone()),
        js_entry_path.clone(),
    );
    store_codegen_cache(build_root, &record)?;
    Ok((expo_manifest, rn_manifest, js_entry_path))
}

fn prepare_js_and_codegen(
    node_bin: &Path,
    build_root: &SafeOutputRoot,
    expo_root: &Path,
    rn_root: &Path,
    options: &RunIosOptions,
    embed_js_bundle: bool,
    env: &EnvSnapshot,
) -> Result<PreparedJsAndCodegen, XdevError> {
    let excludes = resolve_excluded_expo_modules(options.configuration, options.bundler, env);
    let codegen_dir = build_root.path().join("codegen");
    let stamp_input = CodegenStampInput {
        project_dir: &options.project_dir,
        kind: CodegenTargetKind::Expo,
        rn_root,
        expo_root: Some(expo_root),
        excludes: &excludes,
    };
    let stamp = compute_codegen_input_stamp(&stamp_input);
    let (expo_manifest, rn_manifest, js_entry_path) = if can_reuse_codegen(options)
        && let Some(hit) =
            try_load_valid_codegen_cache(build_root, &codegen_dir, CodegenTargetKind::Expo, &stamp)
        && let Some(expo_manifest) = hit.expo_manifest
    {
        emit_build_phase(
            options.output_format,
            "[1/4] Reusing cached Expo JS codegen and autolinking...",
        );
        let entry = if embed_js_bundle {
            resolve_js_entry_file(node_bin, &options.project_dir)
        } else {
            hit.js_entry_path
        };
        (expo_manifest, hit.rn_manifest, entry)
    } else {
        emit_build_phase(
            options.output_format,
            "[1/4] Preparing Expo JS codegen and autolinking...",
        );
        run_fresh_expo_codegen(node_bin, build_root, &codegen_dir, &stamp_input, &stamp)?
    };

    reset_generated(build_root, "main.jsbundle")?;
    reset_generated(build_root, "main.jsbundle.map")?;
    reset_generated(build_root, "bundle-assets")?;
    let js_bundle_path = build_root.path().join("main.jsbundle");
    let bundle_assets_dir = build_root.path().join("bundle-assets");
    if embed_js_bundle {
        export_and_compile(
            options,
            node_bin,
            rn_root,
            &js_bundle_path,
            &bundle_assets_dir,
            |output| {
                let entry = js_entry_path.as_deref();
                export_js_bundle(node_bin, expo_root, entry, options, output)
            },
        )?;
    }
    Ok(PreparedJsAndCodegen {
        expo_manifest,
        rn_manifest,
        codegen_dir,
        js_bundle_path,
        bundle_assets_dir,
        js_entry_path,
    })
}

fn fetch_maven_core_frameworks(
    rn_version: &str,
    hermes_version: &str,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
    output_format: OutputFormat,
    env: &EnvSnapshot,
) -> Result<CoreFrameworkPaths, XdevError> {
    emit_build_phase(
        output_format,
        "[2/4] Fetching React Native and Hermes XCFrameworks...",
    );
    let base_url = resolve_maven_base_url(env.xdev_maven_base_url.as_deref());
    let maven_specs = maven_artifact_urls_with_base(&base_url, rn_version, hermes_version, config);
    let fetched = fetch_maven_artifact_set_with_progress(
        &maven_specs,
        cache_dir,
        frameworks_dir,
        config,
        &artifact_fetch_policy(env),
        output_format == OutputFormat::Human,
    )?;
    Ok(CoreFrameworkPaths {
        react: fetched.react_core.0,
        react_dependencies: fetched.react_dependencies.0,
        hermes: fetched.hermes.0,
        expo_jsi: None,
        expo_core: None,
        expo_worklets: None,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "resolves app target metadata and stages all Expo/RN manifests under 70 lines"
)]
fn prepare_and_stage_expo_app(
    options: &RunIosOptions,
    app_root: &SafeOutputRoot,
    frameworks_dir: &Path,
    project_ios: &Path,
    js_stage: &PreparedJsAndCodegen,
    expo_root: &Path,
    autolinking_root: Option<&Path>,
    core_frameworks: &CoreFrameworkPaths,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    tc: ExpoToolchain<'_>,
    rn_minor: &str,
    target: LinuxBuildTarget,
    packager_host: Option<&str>,
    env: &EnvSnapshot,
) -> Result<(String, String), XdevError> {
    let (app_name, app_ios_src, pbx_bundle_id, deployment_target) = discover_app_target(
        project_ios,
        options.scheme.as_deref(),
        options.configuration,
    )?;
    let expo_public_cfg = read_expo_public_config(tc.node_bin, &options.project_dir, expo_root);
    let bundle_id = resolve_effective_bundle_id(expo_public_cfg.as_ref(), pbx_bundle_id);
    let merged = build_merged_expo_targets(
        &options.project_dir,
        app_root,
        frameworks_dir,
        project_ios,
        js_stage,
        expo_root,
        autolinking_root,
        core_frameworks,
        header_bridge,
        tc,
        rn_minor,
        options.configuration,
        target,
    )?;
    stage_all_expo_manifests(
        options,
        app_root,
        &app_ios_src,
        &app_name,
        &bundle_id,
        &deployment_target,
        expo_root,
        expo_public_cfg.as_ref(),
        js_stage,
        core_frameworks,
        header_bridge,
        merged,
        tc.node_bin,
        target,
        packager_host,
        &tc.sdk.sdk_version,
        env,
    )?;
    Ok((app_name, bundle_id))
}

#[expect(
    clippy::too_many_arguments,
    reason = "top-level assembly coordinator taking explicit typed paths without global state"
)]
fn assemble_and_compile_app(
    options: &RunIosOptions,
    build_root: &SafeOutputRoot,
    frameworks_dir: &Path,
    js_stage: &PreparedJsAndCodegen,
    expo_root: &Path,
    autolinking_root: Option<&Path>,
    core_frameworks: &CoreFrameworkPaths,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    tc: ExpoToolchain<'_>,
    rn_minor: &str,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    slot: BuildCacheSlot<'_>,
    packager_host: Option<&str>,
    jsi_abi: Option<ExpoJsiAbiReport>,
    before_launch: Option<BeforeLaunchHook<'_>>,
    env: &EnvSnapshot,
    timings: &mut BuildPhaseTimings,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let t_stage = Instant::now();
    let app_root = build_root.open_subdir(&configured_subdir(
        target.app_subdir(),
        options.configuration,
    ))?;
    let project_ios = options.project_dir.join("ios");
    let (app_name, bundle_id) = prepare_and_stage_expo_app(
        options,
        &app_root,
        frameworks_dir,
        &project_ios,
        js_stage,
        expo_root,
        autolinking_root,
        core_frameworks,
        header_bridge,
        tc,
        rn_minor,
        target,
        packager_host,
        env,
    )?;
    timings.package = timings.package.saturating_add(t_stage.elapsed());

    let t_swift = Instant::now();
    let swift_path_env = compile_expo_with_xtool(
        build_root,
        &app_root,
        tc,
        env,
        options.configuration,
        options.output_format,
        target,
    )?;
    timings.swift = t_swift.elapsed();
    if options.configuration == BuildConfiguration::Release && !target.is_simulator() {
        let built = app_root.assert_contained(Path::new(&format!("xtool/{app_name}.app")))?;
        crate::expo_release::stamp_release(&built, &tc.sdk.bundle_root, &tc.sdk.sdk_root)?;
    }

    let t_verify = Instant::now();
    let report = verify_and_install_built_app(
        options,
        build_root,
        &app_root,
        &app_name,
        &bundle_id,
        target,
        sim_install,
        slot,
        tc.installer(&swift_path_env, build_root.path(), env),
        packager_host,
        jsi_abi,
        before_launch,
    )?;
    timings.package = timings.package.saturating_add(t_verify.elapsed());
    Ok(report)
}

fn compile_expo_with_xtool(
    build_root: &SafeOutputRoot,
    app_root: &SafeOutputRoot,
    tc: ExpoToolchain<'_>,
    env: &EnvSnapshot,
    config: BuildConfiguration,
    output_format: OutputFormat,
    target: LinuxBuildTarget,
) -> Result<String, XdevError> {
    emit_build_phase(
        output_format,
        &format!(
            "[3/4] Compiling native Expo app via xtool ({})...",
            target.triple()
        ),
    );
    let sdk_cache_base = resolve_cache_base(env);
    let swift_path_env = build_swift_tool_path_cached(
        build_root,
        tc.swift_bin,
        &env.path,
        env.xdev_exe.as_deref(),
        Some(tc.sdk.bundle_root.as_path()),
        sdk_cache_base.as_deref(),
    )?;
    reset_generated(app_root, "xtool")?;
    run_xtool_build_for_triple_with_output(
        tc.xtool_bin,
        app_root.path(),
        &swift_path_env,
        config,
        target.is_simulator().then_some(target.triple()),
        output_format,
    )?;
    Ok(swift_path_env)
}

#[expect(
    clippy::too_many_arguments,
    reason = "stages Swift sources, Info.plist/assets, Package.swift, and xtool.yml under 70 lines"
)]
fn stage_all_expo_manifests(
    options: &RunIosOptions,
    app_root: &SafeOutputRoot,
    app_ios_src: &Path,
    app_name: &str,
    bundle_id: &str,
    deployment_target: &str,
    expo_root: &Path,
    expo_public_cfg: Option<&serde_json::Value>,
    js_stage: &PreparedJsAndCodegen,
    core_frameworks: &CoreFrameworkPaths,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    mut merged: GeneratedTargetSet,
    node_bin: &Path,
    target: LinuxBuildTarget,
    packager_host: Option<&str>,
    sdk_version: &str,
    env: &EnvSnapshot,
) -> Result<(), XdevError> {
    let dev_launcher_autoconnect = copy_app_swift_sources(
        app_root,
        app_ios_src,
        app_name,
        bundle_id,
        options,
        target,
        js_stage,
    )?;
    crate::metro_startup::stage(
        app_root,
        &mut merged,
        target,
        should_embed_js_bundle(options, target),
        options.port,
        Some(&js_stage.expo_manifest),
    )?;
    let expo_updates_root =
        resolve_node_package_root(node_bin, expo_root, "expo-updates/package.json").ok();
    let mut staged = stage_expo_app_resources(
        app_root,
        &ResourceStageRequest {
            project_dir: &options.project_dir,
            app_ios_src,
            app_name,
            bundle_id,
            js_bundle_path: &js_stage.js_bundle_path,
            bundle_assets_dir: &js_stage.bundle_assets_dir,
            js_entry_path: js_stage.js_entry_path.as_deref(),
            expo_updates_root: expo_updates_root.as_deref(),
            expo_public_config: expo_public_cfg,
            rn_manifest: &js_stage.rn_manifest,
            node_bin,
            metro_port: options.port,
            packager_host,
            is_simulator: target.is_simulator(),
            embed_js_bundle: should_embed_js_bundle(options, target),
            dev_launcher_autoconnect,
            sdk_version: Some(sdk_version),
            env,
        },
    )?;
    append_staged_pod_resource_bundles(
        app_root,
        &mut staged.entries,
        &merged.pod_resource_bundles,
    )?;
    write_app_manifests(
        app_root,
        &ExtensionContext {
            project_dir: &options.project_dir,
            app_name,
            app_bundle_id: bundle_id,
            app_deployment_target: deployment_target,
            configuration: options.configuration,
            target,
            sdk_version,
            node_bin,
            env,
        },
        core_frameworks,
        header_bridge,
        merged,
        staged.entries,
        staged.icon_path.as_deref(),
    )
}

fn resolve_effective_bundle_id(
    expo_public_cfg: Option<&serde_json::Value>,
    fallback: String,
) -> String {
    expo_public_cfg
        .and_then(|c| c.get("ios"))
        .and_then(|i| i.get("bundleIdentifier"))
        .and_then(serde_json::Value::as_str)
        .map_or(fallback, str::to_owned)
}

#[expect(
    clippy::too_many_arguments,
    reason = "generates and merges all codegen, Expo, and RN SwiftPM targets under 70 lines"
)]
fn build_merged_expo_targets(
    project_dir: &Path,
    app_root: &SafeOutputRoot,
    frameworks_dir: &Path,
    project_ios: &Path,
    js_stage: &PreparedJsAndCodegen,
    expo_root: &Path,
    autolinking_root: Option<&Path>,
    core_frameworks: &CoreFrameworkPaths,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    tc: ExpoToolchain<'_>,
    rn_minor: &str,
    configuration: BuildConfiguration,
    target: LinuxBuildTarget,
) -> Result<GeneratedTargetSet, XdevError> {
    let macro_flags =
        resolve_expo_macro_plugin_flags(tc.node_bin, expo_root, tc.swift_bin, app_root)?;
    let react_header_subdirs = collect_header_dirs(&header_bridge.react_headers_dir)?;
    let installed_rn_packages: BTreeSet<String> =
        js_stage.rn_manifest.dependencies.keys().cloned().collect();
    let installed_pod_names = collect_installed_pod_names(js_stage, configuration);
    let alias_ctx = PodAliasDiscoveryContext {
        project_dir,
        app_root: app_root.path(),
        project_ios_dir: Some(project_ios),
        ruby_bin: tc.ruby_bin,
        autolinking_root,
        configuration,
        installed_rn_packages: &installed_rn_packages,
    };
    let pod_target_aliases = discover_podspec_target_aliases(
        &alias_ctx,
        &js_stage.expo_manifest,
        &js_stage.rn_manifest,
    )?;
    let ctx = BuildContext {
        project_dir,
        app_root,
        frameworks_root: frameworks_dir,
        codegen_ios_dir: &js_stage.codegen_dir.join("build/generated/ios"),
        header_bridge,
        react_header_subdirs: &react_header_subdirs,
        core_frameworks,
        swift_cpp_include: tc.swift_cpp_inc,
        macro_plugin_flags: &macro_flags,
        rn_minor,
        configuration,
        project_ios_dir: Some(project_ios),
        ruby_bin: tc.ruby_bin,
        platform_dir_suffix: target.platform_dir_suffix(),
        installed_rn_packages: &installed_rn_packages,
        installed_pod_names: &installed_pod_names,
        pod_target_aliases: &pod_target_aliases,
        darwin_sdk_version: Some(tc.sdk.sdk_version.as_str()),
    };

    let mut merged = GeneratedTargetSet::default();
    merged.merge(prepare_codegen_targets(&ctx)?);
    merged.merge(prepare_expo_bootstrap_targets(&ctx, expo_root)?);
    merged.merge(prepare_expo_module_targets(&ctx, &js_stage.expo_manifest)?);
    let expo_packages = js_stage
        .expo_manifest
        .packages_covering_rn(&js_stage.rn_manifest);
    merged.merge(prepare_rn_library_targets(
        &ctx,
        &js_stage.rn_manifest,
        autolinking_root,
        &expo_packages,
    )?);
    check_no_pending_packages(&merged.pending_packages)?;
    merged.check_pod_dependencies(&ctx)?;
    propagate_swift_bridge_flags(&mut merged);
    Ok(merged)
}

fn check_no_pending_packages(pending: &[String]) -> Result<(), XdevError> {
    if pending.is_empty() {
        return Ok(());
    }
    Err(XdevError::new(
        ErrorCode::InvalidManifest,
        format!(
            "native libraries lack SwiftPM or podspec definitions: {}",
            pending.join(", ")
        ),
    ))
}

fn collect_installed_pod_names(
    js_stage: &PreparedJsAndCodegen,
    configuration: BuildConfiguration,
) -> BTreeSet<String> {
    let mut pods: BTreeSet<String> = js_stage
        .rn_manifest
        .dependencies
        .values()
        .filter_map(|dep| dep.platforms.ios.as_ref())
        .filter_map(|ios| ios.podspec_path.file_stem())
        .filter_map(|stem| stem.to_str())
        .map(str::to_owned)
        .collect();
    let flavor = match configuration {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    for module in &js_stage.expo_manifest.modules {
        for pod in &module.pods {
            pods.insert(pod.pod_name.clone());
            let Some(pkg_root) = locate_package_root(&pod.podspec_dir) else {
                continue;
            };
            let archive = pkg_root
                .join("prebuilds/output")
                .join(flavor)
                .join("xcframeworks")
                .join(format!("{}.tar.gz", pod.pod_name));
            if archive.is_file() {
                collect_prebuilt_spm_dep_pod_names(&pkg_root, flavor, &mut pods);
            }
        }
    }
    pods.insert("ReactAppDependencyProvider".to_owned());
    pods
}

fn collect_prebuilt_spm_dep_pod_names(pkg_root: &Path, flavor: &str, pods: &mut BTreeSet<String>) {
    let spm_deps_dir = pkg_root.join("prebuilds/spm-deps");
    let Ok(entries) = fs::read_dir(&spm_deps_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let dep_name = entry.file_name().to_string_lossy().into_owned();
        let dep_xcfw = entry
            .path()
            .join(flavor)
            .join(format!("{dep_name}.xcframework/Info.plist"));
        if dep_xcfw.is_file() {
            pods.insert(dep_name);
        }
    }
}

fn collect_app_binary_map(
    app_root: &Path,
    core_frameworks: &CoreFrameworkPaths,
    extra_binaries: &BTreeMap<String, PathBuf>,
) -> BTreeMap<String, String> {
    let mut binary_map = BTreeMap::new();
    insert_rel_binary(&mut binary_map, app_root, "React", &core_frameworks.react);
    insert_rel_binary(
        &mut binary_map,
        app_root,
        "ReactNativeDependencies",
        &core_frameworks.react_dependencies,
    );
    insert_rel_binary(
        &mut binary_map,
        app_root,
        core_frameworks.hermes_target_name(),
        &core_frameworks.hermes,
    );
    if let Some(jsi) = &core_frameworks.expo_jsi {
        insert_rel_binary(&mut binary_map, app_root, "ExpoModulesJSI", jsi);
    }
    if let Some(core) = &core_frameworks.expo_core {
        insert_rel_binary(&mut binary_map, app_root, "ExpoModulesCore", core);
    }
    if let Some(worklets) = &core_frameworks.expo_worklets {
        insert_rel_binary(&mut binary_map, app_root, "ExpoModulesWorklets", worklets);
    }
    for (name, path) in extra_binaries {
        insert_rel_binary(&mut binary_map, app_root, name, path);
    }
    binary_map
}

fn build_app_swift_flags(
    app_root: &Path,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    target: LinuxBuildTarget,
) -> Vec<String> {
    let mut flags = vec![
        "-Xcc".to_owned(),
        "-ivfsoverlay".to_owned(),
        "-Xcc".to_owned(),
        header_bridge.vfs_yaml_path.to_string_lossy().into_owned(),
        "-Xcc".to_owned(),
        format!("-I{}", header_bridge.react_headers_dir.display()),
        "-Xcc".to_owned(),
        format!(
            "-fmodule-map-file={}",
            header_bridge.app_delegate_modulemap_path.display()
        ),
        "-Xcc".to_owned(),
        "-Wno-incomplete-umbrella".to_owned(),
    ];
    if header_bridge.layout == ReactHeaderLayout::SynthesizedVfs {
        flags.push("-Xcc".to_owned());
        flags.push("-Wno-non-modular-include-in-framework-module".to_owned());
    }
    flags.extend([
        "-Xcc".to_owned(),
        format!("-I{}", app_root.join("Headers/SwiftInterop").display()),
        "-Xcc".to_owned(),
        format!(
            "-I{}",
            app_root
                .join(".build/out/Intermediates.noindex")
                .join(format!(
                    "GeneratedModuleMaps-{}",
                    target.platform_dir_suffix()
                ))
                .display()
        ),
    ]);
    flags
}

fn append_app_podfile_deps(
    app: &ExtensionContext<'_>,
    binary_map: &BTreeMap<String, String>,
    app_deps: &mut Vec<String>,
    merged: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let podfile = PodfileRemoteDeps::load(&app.project_dir.join("ios"))?;
    let mut known_app_names: BTreeSet<String> = binary_map
        .keys()
        .chain(app_deps.iter())
        .map(|name| c99_identifier(name))
        .collect();
    for dep in podfile.pods_for(app.app_name, &c99_identifier(app.app_name)) {
        let pod_base = dep.name.split('/').next().unwrap_or(&dep.name).trim();
        if known_app_names.contains(&c99_identifier(pod_base)) {
            continue;
        }
        let Some(resolved) = podfile.resolve_pod(app.app_name, dep)? else {
            continue;
        };
        resolved
            .source
            .register(&mut merged.remote_packages, &mut merged.targets);
        if !app_deps.contains(&resolved.product_clause) {
            app_deps.push(resolved.product_clause);
        }
        known_app_names.insert(c99_identifier(pod_base));
    }
    Ok(())
}

fn write_app_manifests(
    app_root: &SafeOutputRoot,
    app: &ExtensionContext<'_>,
    core_frameworks: &CoreFrameworkPaths,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    mut merged: GeneratedTargetSet,
    mut resources: Vec<String>,
    icon_path: Option<&str>,
) -> Result<(), XdevError> {
    let binary_map =
        collect_app_binary_map(app_root.path(), core_frameworks, &merged.binary_targets);
    let mut app_deps: Vec<String> = binary_map.keys().cloned().collect();
    for dep in &merged.app_dependencies {
        if !app_deps.contains(dep) {
            app_deps.push(dep.clone());
        }
    }
    append_app_podfile_deps(app, &binary_map, &mut app_deps, &mut merged)?;
    let mut app_swift_flags = build_app_swift_flags(app_root.path(), header_bridge, app.target);
    if app.configuration == BuildConfiguration::Debug {
        app_swift_flags.push("-DEXPO_CONFIGURATION_DEBUG".to_owned());
    }
    app_swift_flags.extend(release_swift_flags(app.configuration));
    app_swift_flags.extend(merged.app_swift_flags);

    let extensions = stage_app_extensions(
        app_root,
        app,
        PackageModules {
            targets: &merged.targets,
            binaries: &binary_map,
            swift_flags: &app_swift_flags,
        },
    )?;
    let mut linker_flags = extensions.app_linker_flags;
    linker_flags.extend(merged.app_linker_flags);
    merged.remote_packages.extend(extensions.remote_packages);
    let extension_products: Vec<String> = extensions
        .manifests
        .iter()
        .map(|extension| extension.product.clone())
        .collect();
    let mut targets = merged.targets;
    crate::expo_targets::extend_targets(&mut targets, extensions.targets);
    let remote_pkgs = deduplicate_remote_package_clauses(&merged.remote_packages);
    let pkg_swift = render_app_package_swift_with_extensions(
        app.app_name,
        app.app_deployment_target,
        &remote_pkgs,
        &binary_map,
        &targets,
        &app_deps,
        &app_swift_flags,
        &linker_flags,
        &extension_products,
    );
    write_app_package_swift_and_invalidate_resolved(app_root, &pkg_swift)?;
    for resource in extensions.app_resources {
        if !resources.contains(&resource) {
            resources.push(resource);
        }
    }
    let xtool_yml = render_xtool_yml_manifest(&XtoolYmlManifest {
        bundle_id: app.app_bundle_id,
        // xtool cannot pick the app's library itself once extensions add theirs.
        product: (!extensions.manifests.is_empty()).then_some(app.app_name),
        info_path: Some("Info.plist"),
        // The linker or `embed_staged_entitlements` applies them instead.
        entitlements_path: None,
        icon_path,
        resources: &resources,
        extensions: &extensions.manifests,
    });
    app_root.write_if_changed(&app_root.path().join("xtool.yml"), xtool_yml.as_bytes())?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies Mach-O gates, signs simulator apps, stages output, and installs"
)]
fn verify_and_install_built_app(
    options: &RunIosOptions,
    build_root: &SafeOutputRoot,
    app_root: &SafeOutputRoot,
    app_name: &str,
    bundle_id: &str,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    slot: BuildCacheSlot<'_>,
    installer: XtoolInstallContext<'_>,
    packager_host: Option<&str>,
    jsi_abi: Option<ExpoJsiAbiReport>,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let built_app_path = app_root
        .path()
        .join("xtool")
        .join(format!("{app_name}.app"));
    emit_build_phase(
        options.output_format,
        &format!("[4/4] Verifying Mach-O gates and preparing {app_name}..."),
    );
    deduplicate_extension_frameworks(&built_app_path)?;
    stage_app_intents(options, app_root, &built_app_path, app_name, target)?;
    embed_staged_entitlements(app_root, &built_app_path, app_name, bundle_id)?;
    if target.is_simulator() {
        prepare_simulator_app_bundle(
            &built_app_path,
            app_name,
            target,
            !should_embed_js_bundle(options, target),
        )?;
    } else {
        finalize_app_bundle_info_plist(&built_app_path)?;
    }
    let (rpath_audit, fabric_audit) =
        verify_expo_gates(app_root, &built_app_path, app_name, target)?;

    let should_install = wants_install(options);
    let app_bundle_path = cache_app_path(build_root.path(), slot.fingerprint, app_name)?;
    copy_app_bundle_to(&built_app_path, &app_bundle_path)?;
    let fingerprint = slot.fingerprint;
    slot.record(app_name, bundle_id, &app_bundle_path, target)?;

    let default_launcher_url = live_metro_default_url(options, target, packager_host);
    let sim_out = install_expo_artifact(
        target,
        sim_install,
        should_install,
        &installer.with_cached_build(fingerprint, options),
        &app_bundle_path,
        bundle_id,
        options,
        default_launcher_url.as_deref(),
        before_launch,
    )?;

    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&app_bundle_path, out_path)?;
    }

    Ok(LinuxExpoBuildReport {
        app_name: app_name.to_owned(),
        bundle_identifier: bundle_id.to_owned(),
        app_bundle_path,
        fingerprint: fingerprint.to_owned(),
        cache_hit: false,
        rpath_audit,
        fabric_audit,
        expo_jsi_abi: jsi_abi,
        target_triple: target.triple().to_owned(),
        simulator: target.is_simulator(),
        simulator_udid: sim_out.udid,
        simulator_name: sim_out.name,
        simulator_pid: sim_out.pid,
        installed: should_install,
        metro: inspect_metro_readiness(
            options,
            should_embed_js_bundle(options, target),
            should_install,
        ),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "dispatches app installation and launch across simctl and USB xtool"
)]
fn install_expo_artifact(
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    should_install: bool,
    installer: &XtoolInstallContext<'_>,
    app_bundle_path: &Path,
    bundle_id: &str,
    options: &RunIosOptions,
    default_launcher_url: Option<&str>,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<SimLaunchOutcome, XdevError> {
    if !should_install {
        return Ok(SimLaunchOutcome::default());
    }
    let launch_args_owned: Vec<String> = match default_launcher_url {
        Some(url) => vec!["--initialUrl".to_owned(), url.to_owned()],
        None => Vec::new(),
    };
    let launch_arg_refs: Vec<&str> = launch_args_owned.iter().map(String::as_str).collect();
    if target.is_simulator() {
        return install_and_launch_on_simulator(
            sim_install,
            app_bundle_path,
            bundle_id,
            &launch_args_owned,
            before_launch,
        );
    }
    install_and_launch_app_in_context(
        installer,
        app_bundle_path,
        bundle_id,
        &options.device,
        &launch_arg_refs,
        before_launch,
    )?;
    Ok(SimLaunchOutcome::default())
}

fn verify_expo_gates(
    app_root: &SafeOutputRoot,
    app_bundle_path: &Path,
    app_name: &str,
    target: LinuxBuildTarget,
) -> Result<(RpathAuditReport, Option<FabricAuditReport>), XdevError> {
    let rpath_audit = verify_rpath_for_target(app_bundle_path, app_name, target)?;

    let provider_mm_path = app_root
        .path()
        .join("Sources/ReactCodegen/RCTThirdPartyComponentsProvider.mm");
    let fabric_audit = if provider_mm_path.is_file() {
        let src = fs::read_to_string(&provider_mm_path)
            .map_err(|err| XdevError::io(&provider_mm_path, &err))?;
        let report = verify_fabric_components(&app_bundle_path.join(app_name), &src)?;
        if !report.missing_classes.is_empty() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "Link Verification Gate failed: missing Fabric component classes: {}",
                    report.missing_classes.join(", ")
                ),
            ));
        }
        Some(report)
    } else {
        None
    };
    Ok((rpath_audit, fabric_audit))
}

struct ExpoCoreArtifacts {
    jsi_xcfw: Option<PathBuf>,
    core_xcfw: Option<PathBuf>,
    worklets_xcfw: Option<PathBuf>,
    jsi_abi: Option<ExpoJsiAbiReport>,
}

fn extract_optional_core_prebuild(
    core_pkg: &Path,
    frameworks_dir: &Path,
    flavor: &str,
    core_ver: &str,
    name: &str,
    output_format: OutputFormat,
) -> Result<Option<PathBuf>, XdevError> {
    let archive = core_pkg
        .join("prebuilds/output")
        .join(flavor)
        .join(format!("xcframeworks/{name}.tar.gz"));
    if !archive.is_file() {
        return Ok(None);
    }
    let extract_dir = frameworks_dir.join(format!("{name}-{core_ver}-{flavor}"));
    let xcfw = extract_dir.join(format!("{name}.xcframework"));
    if !xcfw.join("Info.plist").is_file() {
        extract_tar_gz_safely_with_progress(
            &archive,
            &extract_dir,
            name,
            output_format == OutputFormat::Human,
        )?;
    }
    Ok(Some(xcfw))
}

fn extract_expo_core_prebuilds(
    core_pkg: &Path,
    frameworks_dir: &Path,
    flavor: &str,
    output_format: OutputFormat,
) -> Result<(Option<PathBuf>, Option<PathBuf>), XdevError> {
    let core_ver = read_package_version(core_pkg).unwrap_or_else(|_| "0.0.0".to_owned());
    std::thread::scope(|scope| {
        let core_handle = scope.spawn(|| {
            extract_optional_core_prebuild(
                core_pkg,
                frameworks_dir,
                flavor,
                &core_ver,
                "ExpoModulesCore",
                output_format,
            )
        });
        let worklets_handle = scope.spawn(|| {
            extract_optional_core_prebuild(
                core_pkg,
                frameworks_dir,
                flavor,
                &core_ver,
                "ExpoModulesWorklets",
                output_format,
            )
        });
        let core = core_handle.join().unwrap_or_else(|_| {
            Err(XdevError::new(
                ErrorCode::IoError,
                "ExpoModulesCore extraction thread panicked",
            ))
        })?;
        let worklets = worklets_handle.join().unwrap_or_else(|_| {
            Err(XdevError::new(
                ErrorCode::IoError,
                "ExpoModulesWorklets extraction thread panicked",
            ))
        })?;
        Ok((core, worklets))
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "isolated ExpoModulesJSI cross-build helper with explicit paths"
)]
fn build_and_verify_expo_core(
    build_root: &SafeOutputRoot,
    frameworks_dir: &Path,
    expo_root: &Path,
    rn_root: &Path,
    rn_version: &str,
    rn_minor: &str,
    base_fw: &CoreFrameworkPaths,
    bridge: &xdev_core::overlay::ReactHeaderBridge,
    tc: ExpoToolchain<'_>,
    config: BuildConfiguration,
    output_format: OutputFormat,
    target: LinuxBuildTarget,
    env: &EnvSnapshot,
) -> Result<ExpoCoreArtifacts, XdevError> {
    let flavor = match config {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let core_pkg =
        resolve_node_package_root(tc.node_bin, expo_root, "expo-modules-core/package.json")?;
    let (core_xcfw, worklets_xcfw) =
        extract_expo_core_prebuilds(&core_pkg, frameworks_dir, flavor, output_format)?;

    let Ok(jsi_pkg) =
        resolve_node_package_root(tc.node_bin, &core_pkg, "expo-modules-jsi/package.json").or_else(
            |_| resolve_node_package_root(tc.node_bin, expo_root, "expo-modules-jsi/package.json"),
        )
    else {
        return Ok(ExpoCoreArtifacts {
            jsi_xcfw: None,
            core_xcfw,
            worklets_xcfw,
            jsi_abi: None,
        });
    };

    let jsi_ver = read_package_version(&jsi_pkg).unwrap_or_else(|_| "0.0.0".to_owned());
    let key = expo_jsi_cache_key(
        &jsi_ver,
        rn_version,
        tc.swift_cpp_inc,
        &tc.sdk.sdk_version,
        flavor,
        target,
    );
    let jsi_xcfw = if target.is_simulator() {
        frameworks_dir.join(format!(
            "ExpoModulesJSI-{flavor}-{}-{key}.xcframework",
            target.triple()
        ))
    } else {
        frameworks_dir.join(format!("ExpoModulesJSI-{flavor}-{key}.xcframework"))
    };
    if !jsi_xcfw.join("Info.plist").is_file()
        || !jsi_xcfw
            .join(target.xcfw_slice())
            .join("ExpoModulesJSI.framework/ExpoModulesJSI")
            .is_file()
    {
        compile_expo_jsi_xcframework(
            build_root,
            &jsi_pkg,
            &jsi_xcfw,
            rn_root,
            rn_minor,
            base_fw,
            bridge,
            tc,
            config,
            output_format,
            target,
            env,
        )?;
    }

    let jsi_abi = verify_optional_expo_jsi_abi(core_xcfw.as_deref(), &jsi_xcfw, target)?;
    Ok(ExpoCoreArtifacts {
        jsi_xcfw: Some(jsi_xcfw),
        core_xcfw,
        worklets_xcfw,
        jsi_abi,
    })
}

fn expo_jsi_cache_key(
    jsi_ver: &str,
    rn_version: &str,
    swift_cpp_inc: &Path,
    sdk_version: &str,
    flavor: &str,
    target: LinuxBuildTarget,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        jsi_ver,
        rn_version,
        &swift_cpp_inc.to_string_lossy(),
        sdk_version,
        flavor,
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    if target.is_simulator() {
        hasher.update(target.triple().as_bytes());
        hasher.update([0]);
    }
    let hex_nibble = |n: u8| match n & 0x0f {
        v @ 0..=9 => char::from(b'0' + v),
        v => char::from(b'a' + (v - 10)),
    };
    let digest = hasher.finalize();
    let mut out = String::with_capacity(12);
    for b in digest.get(..6).unwrap_or(&[]) {
        out.push(hex_nibble(b >> 4));
        out.push(hex_nibble(*b));
    }
    out
}

/// Registers the App Intents of the built app and its extensions, and warns about any it cannot.
fn stage_app_intents(
    options: &RunIosOptions,
    app_root: &SafeOutputRoot,
    built_app_path: &Path,
    app_name: &str,
    target: LinuxBuildTarget,
) -> Result<(), XdevError> {
    let platform_dir = swiftbuild_platform_dir(options.configuration, target);
    let report =
        stage_app_intents_metadata(app_root, built_app_path, app_name, platform_dir, target)?;
    for warning in report.warnings {
        drop(writeln!(std::io::stderr(), "[xdev] warning: {warning}"));
    }
    Ok(())
}

const fn swiftbuild_platform_dir(
    config: BuildConfiguration,
    target: LinuxBuildTarget,
) -> &'static str {
    match (config, target.is_simulator()) {
        (BuildConfiguration::Debug, false) => "Debug-iphoneos",
        (BuildConfiguration::Release, false) => "Release-iphoneos",
        (BuildConfiguration::Debug, true) => "Debug-iphonesimulator",
        (BuildConfiguration::Release, true) => "Release-iphonesimulator",
    }
}

fn verify_optional_expo_jsi_abi(
    core_xcfw: Option<&Path>,
    jsi_xcfw: &Path,
    target: LinuxBuildTarget,
) -> Result<Option<ExpoJsiAbiReport>, XdevError> {
    let Some(core_dir) = core_xcfw else {
        return Ok(None);
    };
    let core_bin = locate_expo_core_slice_binary(core_dir, target);
    let jsi_bin = jsi_xcfw
        .join(target.xcfw_slice())
        .join("ExpoModulesJSI.framework/ExpoModulesJSI");
    let Some(core_bin) = core_bin else {
        return Ok(None);
    };
    if !jsi_bin.is_file() {
        return Ok(None);
    }
    let report = verify_expo_jsi_abi(&core_bin, &jsi_bin)?;
    if !report.missing_symbols.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "ExpoModulesJSI ABI gate failed: {} symbols missing",
                report.missing_symbols.len()
            ),
        ));
    }
    Ok(Some(report))
}

fn locate_expo_core_slice_binary(core_dir: &Path, target: LinuxBuildTarget) -> Option<PathBuf> {
    let candidates: &[&str] = if target.is_simulator() {
        &[target.xcfw_slice(), "ios-arm64_x86_64-simulator"]
    } else {
        &["ios-arm64"]
    };
    candidates
        .iter()
        .map(|slice| {
            core_dir
                .join(slice)
                .join("ExpoModulesCore.framework/ExpoModulesCore")
        })
        .find(|p| p.is_file())
}

#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs for ExpoModulesJSI SwiftBuild and ld64.lld relink"
)]
fn compile_expo_jsi_xcframework(
    build_root: &SafeOutputRoot,
    jsi_pkg: &Path,
    out_xcfw: &Path,
    rn_root: &Path,
    rn_minor: &str,
    base_fw: &CoreFrameworkPaths,
    bridge: &xdev_core::overlay::ReactHeaderBridge,
    tc: ExpoToolchain<'_>,
    config: BuildConfiguration,
    output_format: OutputFormat,
    target: LinuxBuildTarget,
    env: &EnvSnapshot,
) -> Result<(), XdevError> {
    let pkg_dir =
        build_root.open_subdir(&configured_subdir(target.expo_jsi_pkg_subdir(), config))?;
    copy_expo_jsi_sources(
        &pkg_dir,
        &jsi_pkg.join("apple/Sources"),
        &pkg_dir.path().join("Sources"),
    )?;
    copy_expo_jsi_sources(
        &pkg_dir,
        &jsi_pkg.join("apple/APINotes"),
        &pkg_dir.path().join("APINotes"),
    )?;

    let modulemap_path = write_expo_jsi_modulemap(&pkg_dir, bridge)?;
    let platform_dir = swiftbuild_platform_dir(config, target);
    let products_dir = pkg_dir
        .path()
        .join(".build/out/Products")
        .join(platform_dir);
    write_expo_jsi_package_swift(
        &pkg_dir,
        rn_root,
        rn_minor,
        base_fw,
        bridge,
        tc.swift_cpp_inc,
        &modulemap_path,
        &products_dir,
        target,
    )?;

    run_expo_jsi_swiftbuild(build_root, &pkg_dir, tc, config, output_format, target, env)?;

    relink_expo_jsi_dylib(
        &pkg_dir,
        &products_dir,
        tc.sdk,
        target,
        base_fw.hermes_target_name(),
    )?;
    package_expo_jsi_xcframework(&pkg_dir, &products_dir, platform_dir, out_xcfw, target)
}

fn run_expo_jsi_swiftbuild(
    build_root: &SafeOutputRoot,
    pkg_dir: &SafeOutputRoot,
    tc: ExpoToolchain<'_>,
    config: BuildConfiguration,
    output_format: OutputFormat,
    target: LinuxBuildTarget,
    env: &EnvSnapshot,
) -> Result<(), XdevError> {
    let toolset_bin = tc.sdk.bundle_root.join("toolset/bin");
    let combined_path = format!(
        "{}:{}:{}",
        toolset_bin.display(),
        tc.swift_bin.parent().unwrap_or(tc.swift_bin).display(),
        env.path
    );
    let extra_platforms = prepare_darwin_platform_overlay_for_build(
        build_root,
        &tc.sdk.bundle_root,
        env.xdev_exe.as_deref(),
        Some(tc.swift_bin),
        Some(tc.swift_cpp_inc),
    )?
    .unwrap_or_else(|| tc.sdk.bundle_root.join("Developer/Platforms"));
    ensure_build_nofile_limit();
    let extra_platforms_str = extra_platforms.to_string_lossy();
    let cfg = xtool_configuration_flag(config);
    let stamp = compute_xcbuilddata_stamp(
        &combined_path,
        cfg,
        Some(target.triple()),
        Some(&extra_platforms),
    );
    invalidate_stale_xcbuilddata(pkg_dir.path(), &stamp)?;
    let label = (output_format == OutputFormat::Human)
        .then(|| format!("swift build ExpoModulesJSI ({cfg}, {})", target.triple()));
    let mut stderr = std::io::stderr();
    let is_tty = stderr.is_terminal();
    let res = run_checked_cmd_with_progress(
        tc.swift_bin,
        &[
            "build",
            "--configuration",
            cfg,
            "--build-system",
            "swiftbuild",
            "--triple",
            target.triple(),
            "--toolset",
            &tc.sdk.toolset_swb_json.to_string_lossy(),
        ],
        pkg_dir.path(),
        &[
            ("PATH", &combined_path),
            ("XCODE_EXTRA_PLATFORM_FOLDERS", extra_platforms_str.as_ref()),
        ],
        label.as_deref(),
        std::time::Duration::from_secs(15),
        is_tty,
        &mut stderr,
    );
    match res {
        Ok(()) => record_xcbuilddata_stamp(pkg_dir.path(), &stamp),
        Err(err) => {
            if has_xcbuilddata_dir(pkg_dir.path()) {
                drop(record_xcbuilddata_stamp(pkg_dir.path(), &stamp));
            }
            Err(err)
        }
    }
}

fn write_expo_jsi_modulemap(
    pkg_dir: &SafeOutputRoot,
    bridge: &xdev_core::overlay::ReactHeaderBridge,
) -> Result<PathBuf, XdevError> {
    let jsi_h = [
        bridge.react_headers_dir.join("React_jsi/jsi/jsi.h"),
        bridge.react_headers_dir.join("jsi/jsi.h"),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "jsi/jsi.h missing from extracted React headers",
        )
    })?;
    let modulemap = format!(
        "module jsi {{\n  umbrella header {:?}\n  export *\n  module * {{ export * }}\n}}\n",
        jsi_h.to_string_lossy()
    );
    pkg_dir.write_if_changed(&pkg_dir.path().join("jsi.modulemap"), modulemap.as_bytes())
}

#[expect(
    clippy::too_many_arguments,
    reason = "emits ExpoModulesJSI Package.swift from explicit paths"
)]
fn write_expo_jsi_package_swift(
    pkg_dir: &SafeOutputRoot,
    rn_root: &Path,
    rn_minor: &str,
    base_fw: &CoreFrameworkPaths,
    bridge: &xdev_core::overlay::ReactHeaderBridge,
    swift_cpp_inc: &Path,
    modulemap_path: &Path,
    products_dir: &Path,
    target: LinuxBuildTarget,
) -> Result<(), XdevError> {
    let (cxx_flags, swift_flags) = build_expo_jsi_compile_flags(
        pkg_dir.path(),
        rn_root,
        rn_minor,
        base_fw,
        bridge,
        swift_cpp_inc,
        modulemap_path,
    );
    let mut link_flags = vec![
        "-Xlinker".to_owned(),
        "-force_load".to_owned(),
        "-Xlinker".to_owned(),
        products_dir
            .join("ExpoModulesJSI.o")
            .to_string_lossy()
            .into_owned(),
        "-Xlinker".to_owned(),
        "-force_load".to_owned(),
        "-Xlinker".to_owned(),
        products_dir
            .join("ExpoModulesJSI-Cxx.o")
            .to_string_lossy()
            .into_owned(),
        "-Xlinker".to_owned(),
        "-install_name".to_owned(),
        "-Xlinker".to_owned(),
        "@rpath/ExpoModulesJSI.framework/ExpoModulesJSI".to_owned(),
    ];
    if target.is_simulator() {
        link_flags.push("-Xlinker".to_owned());
        link_flags.push("-adhoc_codesign".to_owned());
    }
    let rel_react = relative_path(pkg_dir.path(), &base_fw.react);
    let rel_deps = relative_path(pkg_dir.path(), &base_fw.react_dependencies);
    let rel_hermes = relative_path(pkg_dir.path(), &base_fw.hermes);
    let hermes_name = base_fw.hermes_target_name();
    let manifest = format!(
        "// swift-tools-version: 6.2\nimport PackageDescription\nlet package = Package(\n  name: \"ExpoModulesJSI\",\n  platforms: [.iOS(\"16.4\")],\n  products: [.library(name: \"ExpoModulesJSI\", type: .dynamic, targets: [\"ExpoModulesJSI\"])],\n  targets: [\n    .binaryTarget(name: \"React\", path: {:?}),\n    .binaryTarget(name: \"ReactNativeDependencies\", path: {:?}),\n    .binaryTarget(name: {hermes_name:?}, path: {:?}),\n    .target(name: \"ExpoModulesJSI-Cxx\", dependencies: [\"React\", \"ReactNativeDependencies\", {hermes_name:?}], cxxSettings: [.headerSearchPath(\"include/Public\"), .unsafeFlags({})]),\n    .target(name: \"ExpoModulesJSI\", dependencies: [\"ExpoModulesJSI-Cxx\"], swiftSettings: [.interoperabilityMode(.Cxx), .enableUpcomingFeature(\"NonisolatedNonsendingByDefault\"), .enableUpcomingFeature(\"InferIsolatedConformances\"), .unsafeFlags({})], linkerSettings: [.linkedLibrary(\"c++\"), .unsafeFlags({})])\n  ],\n  swiftLanguageModes: [.v6],\n  cxxLanguageStandard: .cxx20\n)\n",
        rel_react.to_string_lossy(),
        rel_deps.to_string_lossy(),
        rel_hermes.to_string_lossy(),
        serde_json::to_string(&cxx_flags).unwrap_or_else(|_| "[]".to_owned()),
        serde_json::to_string(&swift_flags).unwrap_or_else(|_| "[]".to_owned()),
        serde_json::to_string(&link_flags).unwrap_or_else(|_| "[]".to_owned()),
    );
    pkg_dir.write_if_changed(&pkg_dir.path().join("Package.swift"), manifest.as_bytes())?;
    Ok(())
}

fn build_expo_jsi_compile_flags(
    pkg_root: &Path,
    rn_root: &Path,
    rn_minor: &str,
    base_fw: &CoreFrameworkPaths,
    bridge: &xdev_core::overlay::ReactHeaderBridge,
    swift_cpp_inc: &Path,
    modulemap_path: &Path,
) -> (Vec<String>, Vec<String>) {
    let hermes_inc = base_fw
        .hermes
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map_or_else(|| base_fw.hermes.clone(), |r| r.join("include"));
    let headers = [
        swift_cpp_inc.to_path_buf(),
        rn_root.join("ReactCommon"),
        rn_root.join("ReactCommon/jsi"),
        base_fw.react_dependencies.join("Headers"),
        hermes_inc,
    ];
    let mut cxx_flags: Vec<String> = headers
        .iter()
        .map(|p| format!("-I{}", p.display()))
        .collect();
    cxx_flags.extend([
        format!("-fmodule-map-file={}", modulemap_path.display()),
        "-ivfsoverlay".to_owned(),
        bridge.vfs_yaml_path.to_string_lossy().into_owned(),
        format!("-I{}", bridge.react_headers_dir.display()),
        "-DRCT_NEW_ARCH_ENABLED=1".to_owned(),
        "-DREACT_NATIVE_VERSION_MAJOR=0".to_owned(),
        format!("-DREACT_NATIVE_VERSION_MINOR={rn_minor}"),
    ]);
    let mut swift_flags = vec![
        "-Xcc".to_owned(),
        "-ivfsoverlay".to_owned(),
        "-Xcc".to_owned(),
        bridge.vfs_yaml_path.to_string_lossy().into_owned(),
        "-Xcc".to_owned(),
        format!("-I{}", bridge.react_headers_dir.display()),
        "-Xcc".to_owned(),
        format!(
            "-fmodule-map-file={}",
            bridge.app_delegate_modulemap_path.display()
        ),
    ];
    for inc in &headers {
        swift_flags.push("-Xcc".to_owned());
        swift_flags.push(format!("-I{}", inc.display()));
    }
    swift_flags.extend([
        "-Xcc".to_owned(),
        format!("-fmodule-map-file={}", modulemap_path.display()),
        "-Xcc".to_owned(),
        "-iapinotes-modules".to_owned(),
        "-Xcc".to_owned(),
        pkg_root.join("APINotes").to_string_lossy().into_owned(),
        "-enable-library-evolution".to_owned(),
        "-emit-module-interface".to_owned(),
        "-no-verify-emitted-module-interface".to_owned(),
        "-Xfrontend".to_owned(),
        "-clang-header-expose-decls=has-expose-attr".to_owned(),
        "-Xcc".to_owned(),
        "-DREACT_NATIVE_VERSION_MAJOR=0".to_owned(),
        "-Xcc".to_owned(),
        format!("-DREACT_NATIVE_VERSION_MINOR={rn_minor}"),
    ]);
    if bridge.layout == ReactHeaderLayout::SynthesizedVfs {
        cxx_flags.push("-Wno-non-modular-include-in-framework-module".to_owned());
        swift_flags.push("-Xcc".to_owned());
        swift_flags.push("-Wno-non-modular-include-in-framework-module".to_owned());
    }
    (cxx_flags, swift_flags)
}

fn sdk_paths_for_target(
    sdk: &DarwinSdkInfo,
    target: LinuxBuildTarget,
) -> Result<(&Path, &Path, &[PathBuf]), XdevError> {
    if !target.is_simulator() {
        return Ok((&sdk.sdk_root, &sdk.clang_rt_ios, &sdk.library_search_paths));
    }
    let sim_root = sdk.sim_sdk_root.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "Darwin SDK bundle is missing iPhoneSimulator.sdk paths in swift-sdk.json",
        )
    })?;
    let sim_rt = sdk.sim_clang_rt.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "Darwin SDK bundle is missing libclang_rt.iossim.a",
        )
    })?;
    Ok((sim_root, sim_rt, &sdk.sim_library_search_paths))
}

fn relink_expo_jsi_dylib(
    pkg_dir: &SafeOutputRoot,
    products_dir: &Path,
    sdk: &DarwinSdkInfo,
    target: LinuxBuildTarget,
    hermes_name: &str,
) -> Result<(), XdevError> {
    let (syslibroot, clang_rt, extra_lib_paths) = sdk_paths_for_target(sdk, target)?;
    let dylib_out = products_dir.join("libExpoModulesJSI.dylib");
    let mut ld_args = vec![
        "-dylib".to_owned(),
        "-arch".to_owned(),
        target.arch().to_owned(),
        "-platform_version".to_owned(),
        target.ld_platform().to_owned(),
        "16.4".to_owned(),
        sdk.sdk_version.clone(),
        "-syslibroot".to_owned(),
        syslibroot.to_string_lossy().into_owned(),
        "-L".to_owned(),
        sdk.swift_resources
            .join(target.platform_dir_suffix())
            .to_string_lossy()
            .into_owned(),
        "-L".to_owned(),
        syslibroot
            .join("usr/lib/swift")
            .to_string_lossy()
            .into_owned(),
    ];
    for lib_dir in extra_lib_paths {
        ld_args.push("-L".to_owned());
        ld_args.push(lib_dir.to_string_lossy().into_owned());
    }
    if target.is_simulator() {
        ld_args.push("-adhoc_codesign".to_owned());
    }
    ld_args.extend([
        "-F".to_owned(),
        products_dir.to_string_lossy().into_owned(),
        "-framework".to_owned(),
        "React".to_owned(),
        "-framework".to_owned(),
        "ReactNativeDependencies".to_owned(),
        "-framework".to_owned(),
        hermes_name.to_owned(),
        "-framework".to_owned(),
        "Foundation".to_owned(),
        "-lc++".to_owned(),
        "-lobjc".to_owned(),
        "-lSystem".to_owned(),
        "-lswiftCore".to_owned(),
        "-force_load".to_owned(),
        products_dir
            .join("ExpoModulesJSI.o")
            .to_string_lossy()
            .into_owned(),
        "-force_load".to_owned(),
        products_dir
            .join("ExpoModulesJSI-Cxx.o")
            .to_string_lossy()
            .into_owned(),
        clang_rt.to_string_lossy().into_owned(),
        "-install_name".to_owned(),
        "@rpath/ExpoModulesJSI.framework/ExpoModulesJSI".to_owned(),
        "-o".to_owned(),
        dylib_out.to_string_lossy().into_owned(),
    ]);
    let arg_refs: Vec<&str> = ld_args.iter().map(String::as_str).collect();
    run_checked_cmd(&sdk.ld64_lld, &arg_refs, pkg_dir.path(), &[])
}

fn package_expo_jsi_xcframework(
    pkg_dir: &SafeOutputRoot,
    products_dir: &Path,
    platform_dir: &str,
    out_xcfw: &Path,
    target: LinuxBuildTarget,
) -> Result<(), XdevError> {
    let dylib_out = products_dir.join("libExpoModulesJSI.dylib");
    let xcfw_root = SafeOutputRoot::open_or_create(out_xcfw)?;
    let slice = xcfw_root
        .path()
        .join(target.xcfw_slice())
        .join("ExpoModulesJSI.framework");
    let dylib_bytes = fs::read(&dylib_out).map_err(|err| XdevError::io(&dylib_out, &err))?;
    xcfw_root.write_if_changed(&slice.join("ExpoModulesJSI"), &dylib_bytes)?;

    let swift_h = pkg_dir
        .path()
        .join(".build/out/Intermediates.noindex")
        .join(format!(
            "GeneratedModuleMaps-{}",
            target.platform_dir_suffix()
        ))
        .join("ExpoModulesJSI-Swift.h");
    if swift_h.is_file() {
        let bytes = fs::read(&swift_h).map_err(|err| XdevError::io(&swift_h, &err))?;
        xcfw_root.write_if_changed(&slice.join("Headers/ExpoModulesJSI-Swift.h"), &bytes)?;
    }
    copy_plain_dir_into(
        &xcfw_root,
        &pkg_dir
            .path()
            .join("Sources/ExpoModulesJSI-Cxx/include/Public"),
        &slice.join("Headers"),
    )?;
    let iface_rel = format!(
        ".build/out/Intermediates.noindex/ExpoModulesJSI.build/{platform_dir}/ExpoModulesJSI-t.build/Objects-normal/{}/ExpoModulesJSI.swiftinterface",
        target.arch()
    );
    copy_and_clean_swiftmodule(
        &xcfw_root,
        &products_dir.join("ExpoModulesJSI.swiftmodule"),
        &pkg_dir.path().join(iface_rel),
        &slice.join("Modules/ExpoModulesJSI.swiftmodule"),
        target.swiftinterface_name(),
    )?;
    let modulemap = "framework module ExpoModulesJSI {\n  header \"ExpoModulesJSI-Swift.h\"\n  export *\n  explicit module Cxx {\n    requires cplusplus\n    header \"NativeState.h\"\n    export *\n  }\n}\n";
    xcfw_root.write_if_changed(
        &slice.join("Modules/module.modulemap"),
        modulemap.as_bytes(),
    )?;
    let fmwk_plist = build_bundle_info_plist(
        "org.expo.ExpoModulesJSI",
        "ExpoModulesJSI",
        "FMWK",
        Some("ExpoModulesJSI"),
        Some("16.4"),
    )?;
    xcfw_root.write_if_changed(&slice.join("Info.plist"), &fmwk_plist)?;
    let xfwk_plist = build_xcframework_info_plist_for_slice(
        "ExpoModulesJSI",
        target.xcfw_slice(),
        target.arch(),
        target.is_simulator(),
    )?;
    xcfw_root.write_if_changed(&xcfw_root.path().join("Info.plist"), &xfwk_plist)?;
    Ok(())
}

fn copy_and_clean_swiftmodule(
    xcfw_root: &SafeOutputRoot,
    swiftmodule_src: &Path,
    raw_iface_path: &Path,
    dest_dir: &Path,
    target_iface_name: &str,
) -> Result<(), XdevError> {
    if swiftmodule_src.is_dir() {
        let entries =
            fs::read_dir(swiftmodule_src).map_err(|err| XdevError::io(swiftmodule_src, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(swiftmodule_src, &err))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.ends_with(".private.swiftinterface")
                || name_str.ends_with(".package.swiftinterface")
            {
                continue;
            }
            if Path::new(name_str.as_ref())
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("swiftinterface"))
            {
                let text = fs::read_to_string(&path).map_err(|err| XdevError::io(&path, &err))?;
                let cleaned = clean_swiftinterface(&text);
                xcfw_root.write_if_changed(&dest_dir.join(&name), cleaned.as_bytes())?;
            } else {
                let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                xcfw_root.write_if_changed(&dest_dir.join(&name), &bytes)?;
            }
        }
    }
    if raw_iface_path.is_file() {
        let text = fs::read_to_string(raw_iface_path)
            .map_err(|err| XdevError::io(raw_iface_path, &err))?;
        let cleaned = clean_swiftinterface(&text);
        xcfw_root.write_if_changed(&dest_dir.join(target_iface_name), cleaned.as_bytes())?;
    }
    Ok(())
}

fn copy_plain_dir_into(
    safe_root: &SafeOutputRoot,
    src_dir: &Path,
    dest_dir: &Path,
) -> Result<(), XdevError> {
    if !src_dir.is_dir() {
        return Ok(());
    }
    let mut stack = vec![src_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(&dir, &err))?;
            let path = entry.path();
            if entry
                .file_type()
                .map_err(|err| XdevError::io(&path, &err))?
                .is_dir()
            {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(src_dir).unwrap_or(&path);
                let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                safe_root.write_if_changed(&dest_dir.join(rel), &bytes)?;
            }
        }
    }
    Ok(())
}

fn copy_expo_jsi_sources(
    safe_root: &SafeOutputRoot,
    src_dir: &Path,
    dest_dir: &Path,
) -> Result<(), XdevError> {
    if !src_dir.is_dir() {
        return Ok(());
    }
    let mut stack = vec![src_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(&dir, &err))?;
            let path = entry.path();
            if entry
                .file_type()
                .map_err(|err| XdevError::io(&path, &err))?
                .is_dir()
            {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(src_dir).unwrap_or(&path);
                let out_path = dest_dir.join(rel);
                if path.ends_with("Runtime/Values/JavaScriptError.swift") {
                    let raw =
                        fs::read_to_string(&path).map_err(|err| XdevError::io(&path, &err))?;
                    let transformed = transform_expo_jsi_java_script_error(&raw)?;
                    safe_root.write_regenerable_if_changed(&out_path, transformed.as_bytes())?;
                } else {
                    let raw = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                    safe_root.write_regenerable_if_changed(&out_path, &raw)?;
                }
            }
        }
    }
    Ok(())
}

fn require_linux_toolchain(
    probe: &ToolchainProbe,
) -> Result<(&Path, &Path, &Path, &Path, &DarwinSdkInfo), XdevError> {
    let swift_bin = probe.swift_bin.as_deref().ok_or_else(|| {
        XdevError::new(ErrorCode::ProjectNotFound, "Swift toolchain not found")
            .with_hint("run `xdev doctor` to inspect missing Linux build prerequisites")
    })?;
    let swift_inc = probe.swift_cpp_include.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "Swift C++ bridging header (include/swift/bridging) not found",
        )
    })?;
    let xtool_bin = probe.xtool_bin.as_deref().ok_or_else(|| {
        XdevError::new(ErrorCode::ProjectNotFound, "xtool not found on PATH")
            .with_hint("install xtool >= 1.24.0")
    })?;
    let node_bin = probe
        .node_bin
        .as_deref()
        .ok_or_else(|| XdevError::new(ErrorCode::ProjectNotFound, "node not found on PATH"))?;
    let sdk = probe.darwin_sdk.as_ref().ok_or_else(|| {
        XdevError::new(ErrorCode::ProjectNotFound, "Darwin SDK bundle not found")
            .with_hint("run `xtool setup` to install ~/.swiftpm/swift-sdks/darwin.artifactbundle")
    })?;
    Ok((swift_bin, swift_inc, xtool_bin, node_bin, sdk))
}

fn resolve_expo_and_rn_roots(
    node_bin: &Path,
    project_dir: &Path,
) -> Result<(PathBuf, PathBuf, Option<PathBuf>), XdevError> {
    let expo_root = resolve_node_package_root(node_bin, project_dir, "expo/package.json")?;
    let rn_root = resolve_node_package_root(node_bin, project_dir, "react-native/package.json")?;
    let autolinking_root = resolve_node_package_root(
        node_bin,
        &expo_root,
        "expo-modules-autolinking/package.json",
    )
    .ok();
    Ok((expo_root, rn_root, autolinking_root))
}

fn read_package_version(pkg_dir: &Path) -> Result<String, XdevError> {
    let path = pkg_dir.join("package.json");
    let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
    let doc: serde_json::Value = serde_json::from_slice(&bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid {}: {err}", path.display()),
        )
    })?;
    doc.get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("missing `version` field in {}", path.display()),
            )
        })
}

fn invoke_expo_cli_args(
    node_bin: &Path,
    project_dir: &Path,
    expo_root: &Path,
    sub_args: &[&str],
) -> (PathBuf, Vec<String>) {
    let local_bin = project_dir.join("node_modules/.bin/expo");
    if local_bin.is_file() {
        return (
            local_bin,
            sub_args.iter().map(|s| (*s).to_owned()).collect(),
        );
    }
    let expo_cli = expo_root.join("bin/cli");
    let mut args = vec![expo_cli.to_string_lossy().into_owned()];
    args.extend(sub_args.iter().map(|s| (*s).to_owned()));
    (node_bin.to_path_buf(), args)
}

fn ensure_ios_prebuild(
    node_bin: &Path,
    project_dir: &Path,
    expo_root: &Path,
) -> Result<(), XdevError> {
    if project_dir.join("ios").is_dir() {
        return Ok(());
    }
    let (prog, args) = invoke_expo_cli_args(
        node_bin,
        project_dir,
        expo_root,
        &[
            "prebuild",
            "--platform",
            "ios",
            "--no-install",
            "--skip-dependency-update",
            "react,react-native",
        ],
    );
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_checked_cmd(&prog, &refs, project_dir, &[])
}

fn run_expo_autolinking_resolve(
    node_bin: &Path,
    project_dir: &Path,
    expo_root: &Path,
    excludes: &[String],
) -> Result<ExpoAutolinkingManifest, XdevError> {
    let autolinking_bin =
        resolve_node_package_root(node_bin, expo_root, "expo-modules-autolinking/package.json")?
            .join("bin/expo-modules-autolinking.js");
    let mut args = vec![
        autolinking_bin.to_string_lossy().into_owned(),
        "resolve".to_owned(),
        "--platform".to_owned(),
        "apple".to_owned(),
        "--json".to_owned(),
    ];
    for item in excludes {
        args.push("--exclude".to_owned());
        args.push(item.clone());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let stdout = capture_checked_cmd(node_bin, &refs, project_dir)?;
    parse_expo_autolinking(&stdout)
}

fn run_rn_autolinking_config(
    node_bin: &Path,
    project_dir: &Path,
    expo_root: &Path,
) -> Result<(RnAutolinkingManifest, Vec<u8>), XdevError> {
    let autolinking_bin =
        resolve_node_package_root(node_bin, expo_root, "expo-modules-autolinking/package.json")?
            .join("bin/expo-modules-autolinking.js");
    let stdout = capture_checked_cmd(
        node_bin,
        &[
            &autolinking_bin.to_string_lossy(),
            "react-native-config",
            "--platform",
            "ios",
            "--json",
        ],
        project_dir,
    )?;
    let parsed = parse_rn_autolinking(&stdout)?;
    Ok((parsed, stdout))
}

fn run_rn_codegen(
    node_bin: &Path,
    project_dir: &Path,
    rn_root: &Path,
    codegen_dir: &Path,
    rn_manifest_raw: &[u8],
) -> Result<(), XdevError> {
    let al_dir = codegen_dir.join("build/generated/autolinking");
    fs::create_dir_all(&al_dir).map_err(|err| XdevError::io(&al_dir, &err))?;
    fs::write(al_dir.join("autolinking.json"), rn_manifest_raw)
        .map_err(|err| XdevError::io(&al_dir, &err))?;
    let script = rn_root.join("scripts/generate-codegen-artifacts.js");
    run_checked_cmd(
        node_bin,
        &[
            &script.to_string_lossy(),
            "--path",
            &project_dir.to_string_lossy(),
            "--targetPlatform",
            "ios",
            "--outputPath",
            &codegen_dir.to_string_lossy(),
        ],
        project_dir,
        &[],
    )
}

fn run_linux_expo_provider_gen(
    node_bin: &Path,
    project_dir: &Path,
    codegen_dir: &Path,
    manifest: &ExpoAutolinkingManifest,
) -> Result<(), XdevError> {
    let target = codegen_dir.join("ExpoModulesProvider.swift");
    let mut args = vec![
        "-e".to_owned(),
        EXPO_LINUX_PROVIDER_SCRIPT.to_owned(),
        project_dir.to_string_lossy().into_owned(),
        target.to_string_lossy().into_owned(),
    ];
    for module in &manifest.modules {
        args.push(module.package_name.clone());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_checked_cmd(node_bin, &refs, project_dir, &[])
}

fn resolve_js_entry_file(node_bin: &Path, project_dir: &Path) -> Option<PathBuf> {
    let pkg_json = project_dir.join("package.json");
    let script = format!(
        "const r=require('node:module').createRequire({:?}); const m=r('./package.json').main; if (m) console.log(r.resolve(m));",
        pkg_json.to_string_lossy()
    );
    let out = capture_checked_cmd(node_bin, &["-e", &script], project_dir).ok()?;
    let trimmed = String::from_utf8_lossy(&out).trim().to_owned();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn read_expo_public_config(
    node_bin: &Path,
    project_dir: &Path,
    expo_root: &Path,
) -> Option<serde_json::Value> {
    let (prog, args) = invoke_expo_cli_args(
        node_bin,
        project_dir,
        expo_root,
        &["config", "--type", "public", "--json"],
    );
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = capture_checked_cmd(&prog, &refs, project_dir).ok()?;
    serde_json::from_slice(&out).ok()
}

// A cold Expo 57 export used about 250 MiB per additional worker. More than four would
// still be faster, but took twice the memory of two. Budget 1 GiB each for larger
// transforms, leave 2 GiB for other work and share the CPUs. Little free memory never
// means fewer than two workers, which need less than 1 GiB in total.
fn bundle_workers(cpus: usize, available_bytes: Option<u64>) -> usize {
    const WORKERS_MAX: usize = 4;
    let cpu_limit = (cpus / 2).clamp(2, WORKERS_MAX).min(cpus.max(1));
    let Some(bytes) = available_bytes else {
        return cpu_limit.min(2);
    };
    let gib = bytes / (1024 * 1024 * 1024);
    let memory_limit = gib.saturating_sub(2).max(2);
    cpu_limit.min(usize::try_from(memory_limit).unwrap_or(WORKERS_MAX))
}

fn bundle_memory_available(proc_root: &Path, cgroup_root: &Path) -> Option<u64> {
    const METADATA_BYTES_MAX: u64 = 16 * 1024;
    let read = |path: &Path| {
        let bytes = crate::build_common::read_bounded_bytes(path, METADATA_BYTES_MAX).ok()?;
        String::from_utf8(bytes).ok()
    };
    let meminfo = read(&proc_root.join("meminfo"))?;
    let field = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib = field
        .trim()
        .strip_suffix(" kB")?
        .trim()
        .parse::<u64>()
        .ok()?;
    let mut available = kib.checked_mul(1024)?;

    // A parent cgroup can constrain the entire build even when our scope says "max".
    let membership = read(&proc_root.join("self/cgroup"))?;
    let relative = Path::new(
        membership
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))?,
    );
    if relative
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    for ancestor in relative.ancestors() {
        let dir = cgroup_root.join(ancestor);
        let limit = dir.join("memory.max");
        if dir == cgroup_root && !limit.try_exists().ok()? {
            break;
        }
        let max = read(&limit)?;
        if max.trim() != "max" {
            let used = read(&dir.join("memory.current"))?.trim().parse().ok()?;
            available = available.min(max.trim().parse::<u64>().ok()?.saturating_sub(used));
        }
    }
    Some(available)
}

fn export_js_bundle(
    node_bin: &Path,
    expo_root: &Path,
    js_entry: Option<&Path>,
    options: &RunIosOptions,
    output: BundleOutput<'_>,
) -> Result<(), XdevError> {
    let project_dir = options.project_dir.as_path();
    let dev_flag = if options.bundler == BundlerPolicy::Skip
        || options.configuration == BuildConfiguration::Release
    {
        "false"
    } else {
        "true"
    };
    let bundle_str = output.bundle.to_string_lossy().into_owned();
    let assets_str = output.assets_dir.to_string_lossy().into_owned();
    let entry_str = js_entry.map(|p| p.to_string_lossy().into_owned());
    let cpus = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    let memory = bundle_memory_available(Path::new("/proc"), Path::new("/sys/fs/cgroup"));
    let workers = bundle_workers(cpus, memory).to_string();
    let mut sub_args = vec![
        "export:embed",
        "--platform",
        "ios",
        "--dev",
        dev_flag,
        "--bundle-output",
        bundle_str.as_str(),
        "--assets-dest",
        assets_str.as_str(),
        "--max-workers",
        workers.as_str(),
    ];
    let bytecode_args = output.bytecode_args();
    sub_args.extend(bytecode_args.iter().map(String::as_str));
    if let Some(entry) = entry_str.as_deref() {
        sub_args.push("--entry-file");
        sub_args.push(entry);
    }
    let (prog, args) = invoke_expo_cli_args(node_bin, project_dir, expo_root, &sub_args);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_checked_cmd(&prog, &refs, project_dir, &[])
}

fn discover_app_target(
    project_ios: &Path,
    requested_scheme: Option<&str>,
    configuration: BuildConfiguration,
) -> Result<(String, PathBuf, String, String), XdevError> {
    let target = discover_configured_target(
        project_ios,
        requested_scheme,
        find_app_delegate_folder(project_ios),
        "16.4",
        configuration,
    )?;
    Ok((
        target.app_name,
        target.app_ios_src,
        target.bundle_id,
        target.deployment_target,
    ))
}

fn find_app_delegate_folder(project_ios: &Path) -> Option<String> {
    let entries = fs::read_dir(project_ios).ok()?;
    for entry in entries.flatten() {
        if entry.path().join("AppDelegate.swift").is_file() {
            return Some(entry.file_name().to_string_lossy().into_owned());
        }
    }
    None
}

/// Stages the app's Swift sources and returns whether dev-launcher auto-connect was injected.
fn copy_app_swift_sources(
    app_root: &SafeOutputRoot,
    app_ios_src: &Path,
    app_name: &str,
    bundle_id: &str,
    options: &RunIosOptions,
    target: LinuxBuildTarget,
    js_stage: &PreparedJsAndCodegen,
) -> Result<bool, XdevError> {
    let project_ios = options.project_dir.join("ios");
    let target_dir = app_root.path().join("Sources").join(app_name);
    let entries = fs::read_dir(app_ios_src).map_err(|err| XdevError::io(app_ios_src, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(app_ios_src, &err))?;
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("swift"))
        {
            let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
            app_root.write_regenerable_if_changed(&target_dir.join(entry.file_name()), &bytes)?;
        }
    }
    copy_root_swift_if_needed(app_root, &project_ios, app_ios_src, &target_dir)?;
    stage_modules_provider(
        app_root,
        &target_dir,
        &js_stage.codegen_dir,
        options.configuration,
        should_embed_js_bundle(options, target),
        &js_stage.expo_manifest,
        &app_groups(
            &options.project_dir,
            app_name,
            bundle_id,
            options.configuration,
            target,
        )?,
    )
}

fn resolve_expo_macro_plugin_flags(
    node_bin: &Path,
    expo_root: &Path,
    swift: &Path,
    app: &SafeOutputRoot,
) -> Result<Vec<String>, XdevError> {
    let expo_pkg = expo_root.join("package.json");
    let script = format!(
        "const m=require('node:module'); const er=m.createRequire({:?}); const cr=m.createRequire(er.resolve('expo-modules-core/package.json')); console.log(cr('expo-modules-macros').getScannerBinaryPath());",
        expo_pkg.to_string_lossy()
    );
    let scanner = capture_checked_cmd(node_bin, &["-e", &script], expo_root)
        .ok()
        .map(|out| PathBuf::from(String::from_utf8_lossy(&out).trim()))
        .filter(|path| path.is_absolute() && crate::toolchain::executable(path));
    let tool = if let Some(scanner) = scanner {
        scanner
    } else {
        let Ok(core) =
            resolve_node_package_root(node_bin, expo_root, "expo-modules-core/package.json")
        else {
            return Ok(Vec::new());
        };
        let Ok(plugin) = resolve_node_package_root(
            node_bin,
            &core,
            "@expo/expo-modules-macros-plugin/package.json",
        ) else {
            return Ok(Vec::new());
        };
        build_host_macros(swift, &plugin.join("apple"), app)?
    };
    Ok(vec![
        "-Xfrontend".to_owned(),
        "-load-plugin-executable".to_owned(),
        "-Xfrontend".to_owned(),
        format!("{}#ExpoModulesMacros", tool.display()),
    ])
}

// Expo 57 ships a Darwin executable. Stage only the package inputs so SwiftPM
// can update its lockfile and scratch directory without touching node_modules.
fn build_host_macros(
    swift: &Path,
    source: &Path,
    app: &SafeOutputRoot,
) -> Result<PathBuf, XdevError> {
    use crate::build_common::read_bounded_bytes;
    const INPUT_BYTES_MAX: u64 = 8 * 1024 * 1024;
    let mut files = crate::expo_targets::walk_package_files(&source.join("Sources"))?;
    files.push(source.join("Package.swift"));
    if source.join("Package.resolved").is_file() {
        files.push(source.join("Package.resolved"));
    }
    let mut remaining = INPUT_BYTES_MAX;
    let mut inputs = Vec::new();
    let mut hash = Sha256::new();
    hash.update(capture_checked_cmd(swift, &["--version"], app.path())?);
    for path in &files {
        let rel = path.strip_prefix(source).map_err(|_| {
            XdevError::new(ErrorCode::InvalidManifest, "invalid Expo macro source path")
        })?;
        let bytes = read_bounded_bytes(path, remaining).map_err(|e| XdevError::io(path, &e))?;
        remaining = remaining.saturating_sub(bytes.len() as u64);
        let name = rel.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name);
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(&bytes);
        inputs.push((rel, bytes));
    }
    let root = app.open_subdir(Path::new(&format!(".xdev-macros/{:x}", hash.finalize())))?;
    let binary = root.assert_contained(Path::new("ExpoModulesMacros"))?;
    if crate::toolchain::executable(&binary) && binary.metadata().is_ok_and(|m| m.len() > 0) {
        return Ok(binary);
    }

    // The build lock covers this cache. Keep SwiftPM away from stale scratch
    // files and publish only the final executable after a successful build.
    let stage = xdev_core::overlay::StagingDir::create(root.path())?;
    let package = root.open_subdir(&stage.path().join("apple"))?;
    for (rel, bytes) in inputs {
        package.write_regenerable_if_changed(rel, &bytes)?;
    }
    let product = compile_host_macros(swift, &package)?;
    fs::File::open(&product)
        .and_then(|file| file.sync_all())
        .map_err(|err| XdevError::io(&product, &err))?;
    fs::rename(&product, &binary).map_err(|err| XdevError::io(&binary, &err))?;
    Ok(binary)
}

fn compile_host_macros(swift: &Path, package: &SafeOutputRoot) -> Result<PathBuf, XdevError> {
    let mut args = vec![
        "build",
        "--configuration",
        "release",
        "--static-swift-stdlib",
    ];
    run_checked_cmd(swift, &args, package.path(), &[]).map_err(|err| {
        err.with_hint(
            "Expo 57 needs a Linux host build of ExpoModulesMacros. Check that SwiftPM can resolve SwiftSyntax.",
        )
    })?;
    // SwiftBuild and the older SwiftPM backend use different product layouts.
    args.push("--show-bin-path");
    let output = capture_checked_cmd(swift, &args, package.path())?;
    let bin = PathBuf::from(String::from_utf8_lossy(&output).trim());
    for name in ["ExpoModulesMacros", "ExpoModulesMacros-tool"] {
        let product = package.assert_contained(&bin.join(name))?;
        if crate::toolchain::executable(&product) && product.metadata().is_ok_and(|m| m.len() > 0) {
            return Ok(product);
        }
    }
    Err(XdevError::new(
        ErrorCode::IoError,
        "SwiftPM did not produce an executable ExpoModulesMacros host plugin",
    ))
}

fn insert_rel_binary(map: &mut BTreeMap<String, String>, base: &Path, name: &str, path: &Path) {
    let rel = relative_path(base, path);
    map.insert(name.to_owned(), rel.to_string_lossy().into_owned());
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::io::{Read, Write};
    #[cfg(unix)]
    use std::os::unix::net::UnixListener;
    #[cfg(unix)]
    use std::thread;

    #[cfg(unix)]
    use plist::{Dictionary, Value};
    #[cfg(unix)]
    use tempfile::TempDir;
    #[cfg(unix)]
    use xdev_core::model::{BuildCachePolicy, DEFAULT_METRO_PORT, RebundlePolicy};

    use xdev_core::model::{DeviceSelector, InstallPolicy};

    use super::*;
    use crate::build_common::LaunchStage;
    use crate::build_common::resolve_linux_build_target as resolve_expo_build_target;
    #[cfg(unix)]
    use crate::usbmux::encode_usbmux_plist_packet;

    #[cfg(unix)]
    #[test]
    fn expo_57_builds_macros_outside_node_modules_and_reuses_only_matching_sources() {
        use crate::nitro_ui::write_executable_shim;
        let tmp = tempfile::tempdir().unwrap();
        let root = SafeOutputRoot::open_or_create(tmp.path()).unwrap();
        let app = root.open_subdir(Path::new("app")).unwrap();
        let expo = root.path().join("node_modules/expo");
        let core = expo.join("node_modules/expo-modules-core");
        let plugin = core.join("node_modules/@expo/expo-modules-macros-plugin");
        let source = plugin.join("apple/Sources/ExpoModulesMacros/Plugin.swift");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        for package in [&expo, &core, &plugin] {
            fs::write(package.join("package.json"), "{}").unwrap();
        }
        fs::write(plugin.join("apple/Package.swift"), "manifest").unwrap();
        fs::write(&source, "first").unwrap();
        let node = write_executable_shim(&root, "node", "#!/bin/sh\nexit 1\n").unwrap();
        let swift = write_executable_shim(
            &root,
            "swift",
            r#"#!/bin/sh
set -eu
if [ "$1" = --version ]; then echo Swift; exit 0; fi
test "$1" = build
test "$4" = --static-swift-stdlib
bin="$PWD/.build/out/Products/Release-linux-x86_64"
if [ "${5:-}" = --show-bin-path ]; then echo "$bin"; exit 0; fi
input=Sources/ExpoModulesMacros/Plugin.swift
name=ExpoModulesMacros
if [ "$(cat "$input")" = second ]; then name=ExpoModulesMacros-tool; fi
mkdir -p "$bin"
cp "$input" "$bin/$name"
chmod +x "$bin/$name"
echo built >> "$0.calls"
"#,
        )
        .unwrap();
        let flags = || resolve_expo_macro_plugin_flags(&node, &expo, &swift, &app).unwrap();
        let first = flags();
        assert!(first[3].contains(".xdev-macros/"));
        assert_eq!(first, flags());
        fs::write(&source, "second").unwrap();
        let second = flags();
        assert_ne!(first, second);
        assert_eq!(second, flags());
        assert_eq!(
            fs::read_to_string(swift.with_extension("calls")).unwrap(),
            "built\nbuilt\n"
        );
        assert!(!plugin.join("apple/.build").exists());
    }

    #[cfg(unix)]
    #[test]
    fn expo_57_rejects_macro_products_outside_the_staged_package() {
        let tmp = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(tmp.path()).unwrap();
        let package = root.open_subdir(Path::new("apple")).unwrap();
        let swift = crate::nitro_ui::write_executable_shim(
            &root,
            "swift",
            r#"#!/bin/sh
set -eu
if [ "${5:-}" = --show-bin-path ]; then echo "$PWD"; exit 0; fi
ln -s "$0" ExpoModulesMacros
"#,
        )
        .unwrap();
        let err = compile_host_macros(&swift, &package).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
    }

    #[cfg(unix)]
    #[test]
    fn expo_58_uses_the_scanner_without_a_swift_build() {
        let tmp = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(tmp.path()).unwrap();
        let node = crate::nitro_ui::write_executable_shim(
            &root,
            "node",
            r#"#!/bin/sh
echo "$0"
"#,
        )
        .unwrap();
        let flags = resolve_expo_macro_plugin_flags(
            &node,
            root.path(),
            &root.path().join("missing-swift"),
            &root,
        )
        .unwrap();
        assert_eq!(flags[3], format!("{}#ExpoModulesMacros", node.display()));
        assert!(!root.path().join(".xdev-macros").exists());
    }

    #[test]
    fn bundle_workers_share_cpus_and_bound_memory() {
        const GIB: u64 = 1 << 30;
        for (cpus, gib, expected) in [
            (1, 16, 1),
            (2, 16, 2),
            (4, 16, 2),
            (8, 16, 4),
            (12, 8, 4),
            (128, 128, 4),
            (12, 6, 4),
            (12, 5, 3),
            (12, 4, 2),
            (12, 2, 2),
            (12, 0, 2),
            (1, 0, 1),
        ] {
            assert_eq!(bundle_workers(cpus, Some(gib * GIB)), expected);
        }
        assert_eq!(bundle_workers(12, None), 2);
        assert_eq!(bundle_workers(1, None), 1);
    }

    #[test]
    fn bundle_memory_respects_host_and_parent_cgroup() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let groups = root.join("groups");
        fs::create_dir(root.join("self"))?;
        fs::create_dir_all(groups.join("parent/leaf"))?;
        fs::write(root.join("meminfo"), "MemAvailable:  4096 kB\n")?;
        fs::write(root.join("self/cgroup"), "0::/parent/leaf\n")?;
        fs::write(groups.join("parent/leaf/memory.max"), "max\n")?;
        fs::write(groups.join("parent/memory.max"), "max\n")?;
        assert_eq!(bundle_memory_available(root, &groups), Some(4096 * 1024));
        fs::write(groups.join("parent/memory.max"), "3000\n")?;
        assert_eq!(bundle_memory_available(root, &groups), None);
        fs::write(groups.join("parent/memory.current"), "1200\n")?;
        assert_eq!(bundle_memory_available(root, &groups), Some(1800));
        fs::write(root.join("meminfo"), "MemAvailable: unknown\n")?;
        assert_eq!(bundle_memory_available(root, &groups), None);
        Ok(())
    }

    #[cfg(unix)]
    const SAMPLE_SIM_INVENTORY: &str = r#"{
  "runtimes": [
    {"identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-5", "isAvailable": true, "name": "iOS 26.5", "platform": "iOS", "supportedArchitectures": ["arm64", "x86_64"], "version": "26.5"},
    {"identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-0", "isAvailable": true, "name": "iOS 27.0", "platform": "iOS", "supportedArchitectures": ["arm64"], "version": "27.0"}
  ],
  "devices": {
    "com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
      {"udid": "11111111-1111-4111-8111-111111111111", "name": "iPhone 17e", "state": "Shutdown", "isAvailable": true}
    ],
    "com.apple.CoreSimulator.SimRuntime.iOS-27-0": [
      {"udid": "33333333-3333-4333-8333-333333333333", "name": "iPhone 18", "state": "Shutdown", "isAvailable": true}
    ]
  }
}"#;

    #[cfg(unix)]
    const EMPTY_SIM_INVENTORY: &str = r#"{"runtimes": [], "devices": {}}"#;

    #[cfg(unix)]
    fn base_options(project_dir: &Path) -> RunIosOptions {
        RunIosOptions {
            project_dir: project_dir.to_path_buf(),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: DEFAULT_METRO_PORT,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Human,
        }
    }

    #[cfg(unix)]
    fn write_mock_simctl(dir: &Path, inventory_json: &str) -> PathBuf {
        let inv_path = dir.join("inventory.json");
        fs::write(&inv_path, inventory_json).unwrap();
        let simctl = dir.join("simctl");
        let script = format!(
            "#!/bin/sh\nset -eu\nPATH=\"$PATH:/usr/bin:/bin\"\nif [ \"${{1:-}}\" = \"list\" ]; then exec cat \"{}\"; fi\nexit 64\n",
            inv_path.display()
        );
        fs::write(&simctl, script).unwrap();
        crate::test_support::make_executable(&simctl).unwrap();
        simctl
    }

    #[cfg(unix)]
    fn spawn_mock_usbmuxd(sock_path: &Path, udids: &[&str]) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(sock_path).unwrap();
        let owned: Vec<String> = udids.iter().map(|s| (*s).to_owned()).collect();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf).unwrap();
            let total_len = usize::try_from(u32::from_le_bytes(len_buf)).unwrap();
            let mut req_body = vec![0u8; total_len - 4];
            stream.read_exact(&mut req_body).unwrap();

            let mut entries = Vec::with_capacity(owned.len());
            for (idx, udid) in owned.into_iter().enumerate() {
                let mut props = Dictionary::new();
                props.insert("SerialNumber".to_owned(), Value::String(udid));
                props.insert("ConnectionType".to_owned(), Value::String("USB".to_owned()));
                props.insert("ProductID".to_owned(), Value::Integer(4776u64.into()));
                let mut entry = Dictionary::new();
                entry.insert(
                    "DeviceID".to_owned(),
                    Value::Integer(u64::try_from(idx + 1).unwrap().into()),
                );
                entry.insert("Properties".to_owned(), Value::Dictionary(props));
                entries.push(Value::Dictionary(entry));
            }
            let mut response = Dictionary::new();
            response.insert("DeviceList".to_owned(), Value::Array(entries));
            let frame = encode_usbmux_plist_packet(1, &response).unwrap();
            stream.write_all(&frame).unwrap();
        })
    }

    #[cfg(unix)]
    fn env_with(simctl: Option<PathBuf>, usbmux_sock: &Path) -> EnvSnapshot {
        EnvSnapshot {
            xtoolbox_simctl: simctl,
            usbmuxd_socket_address: Some(usbmux_sock.to_string_lossy().into_owned()),
            ..EnvSnapshot::default()
        }
    }

    #[cfg(unix)]
    fn expected_auto_sim_target() -> LinuxBuildTarget {
        if cfg!(target_arch = "x86_64") {
            LinuxBuildTarget::SimulatorX86_64
        } else {
            LinuxBuildTarget::SimulatorArm64
        }
    }

    #[cfg(unix)]
    #[test]
    fn auto_device_defaults_to_available_simulator_without_simulator_flag() {
        let dir = TempDir::new().unwrap();
        let simctl = write_mock_simctl(dir.path(), SAMPLE_SIM_INVENTORY);
        let env = env_with(Some(simctl), &dir.path().join("missing-usbmuxd.sock"));
        let opts = base_options(dir.path());

        let (target, sim_install) = resolve_expo_build_target(&opts, true, &env).unwrap();
        assert_eq!(target, expected_auto_sim_target());
        let sim = sim_install.unwrap();
        let expected_name = if cfg!(target_arch = "x86_64") {
            "iPhone 17e"
        } else {
            "iPhone 18"
        };
        assert_eq!(sim.device.device.name, expected_name);

        let (no_inst_target, no_inst_sim) = resolve_expo_build_target(&opts, false, &env).unwrap();
        assert_eq!(no_inst_target, expected_auto_sim_target());
        assert!(no_inst_sim.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn auto_device_prefers_booted_simulator_over_shutdown() {
        let dir = TempDir::new().unwrap();
        let booted_inv = r#"{
  "runtimes": [
    {"identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-5", "isAvailable": true, "name": "iOS 26.5", "platform": "iOS", "supportedArchitectures": ["arm64", "x86_64"], "version": "26.5"}
  ],
  "devices": {
    "com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
      {"udid": "11111111-1111-4111-8111-111111111111", "name": "iPhone 17e", "state": "Shutdown", "isAvailable": true},
      {"udid": "22222222-2222-4222-8222-222222222222", "name": "iPad Air", "state": "Booted", "isAvailable": true}
    ]
  }
}"#;
        let simctl = write_mock_simctl(dir.path(), booted_inv);
        let env = env_with(Some(simctl), &dir.path().join("missing-usbmuxd.sock"));
        let opts = base_options(dir.path());

        let (target, sim_install) = resolve_expo_build_target(&opts, true, &env).unwrap();
        assert_eq!(target, expected_auto_sim_target());
        assert_eq!(
            sim_install.unwrap().device.device.udid,
            "22222222-2222-4222-8222-222222222222"
        );
    }

    #[cfg(unix)]
    #[test]
    fn named_simulator_resolves_without_simulator_flag() {
        let dir = TempDir::new().unwrap();
        let simctl = write_mock_simctl(dir.path(), SAMPLE_SIM_INVENTORY);
        let env = env_with(Some(simctl), &dir.path().join("missing-usbmuxd.sock"));

        let mut opts_17e = base_options(dir.path());
        opts_17e.device = DeviceSelector::Named("iPhone 17e".to_owned());
        let (target_17e, sim_17e) = resolve_expo_build_target(&opts_17e, true, &env).unwrap();
        assert_eq!(target_17e, expected_auto_sim_target());
        assert_eq!(sim_17e.unwrap().device.device.name, "iPhone 17e");

        let mut opts_18 = base_options(dir.path());
        opts_18.device = DeviceSelector::Named("iPhone 18".to_owned());
        let (target_18, sim_18) = resolve_expo_build_target(&opts_18, true, &env).unwrap();
        assert_eq!(target_18, LinuxBuildTarget::SimulatorArm64);
        assert_eq!(sim_18.unwrap().device.device.name, "iPhone 18");
    }

    #[cfg(unix)]
    #[test]
    fn named_usb_udid_targets_device_arm64_even_when_simulator_exists() {
        let dir = TempDir::new().unwrap();
        let simctl = write_mock_simctl(dir.path(), SAMPLE_SIM_INVENTORY);
        let sock_path = dir.path().join("usbmuxd.sock");
        let server = spawn_mock_usbmuxd(&sock_path, &["00008120-USB-TEST"]);
        let env = env_with(Some(simctl), &sock_path);

        let mut opts = base_options(dir.path());
        opts.device = DeviceSelector::Named("00008120-usb-test".to_owned());
        let (target, sim_install) = resolve_expo_build_target(&opts, true, &env).unwrap();
        server.join().unwrap();

        assert_eq!(target, LinuxBuildTarget::DeviceArm64);
        assert!(sim_install.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn generic_device_respects_explicit_simulator_flag_override() {
        let dir = TempDir::new().unwrap();
        let simctl = write_mock_simctl(dir.path(), SAMPLE_SIM_INVENTORY);
        let env = env_with(Some(simctl), &dir.path().join("missing-usbmuxd.sock"));

        let mut generic_opts = base_options(dir.path());
        generic_opts.device = DeviceSelector::GenericBuildOnly;
        generic_opts.install = InstallPolicy::SkipInstall;
        let (target_dev, sim_dev) = resolve_expo_build_target(&generic_opts, false, &env).unwrap();
        assert_eq!(target_dev, LinuxBuildTarget::DeviceArm64);
        assert!(sim_dev.is_none());

        generic_opts.simulator = true;
        let (target_sim, sim_sim) = resolve_expo_build_target(&generic_opts, false, &env).unwrap();
        assert_eq!(target_sim, expected_auto_sim_target());
        assert!(sim_sim.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn auto_install_without_simulator_or_usb_errors_and_falls_back_when_usb_or_no_install() {
        let dir = TempDir::new().unwrap();
        let simctl = write_mock_simctl(dir.path(), EMPTY_SIM_INVENTORY);
        let missing_sock = dir.path().join("missing-usbmuxd.sock");
        let env_none = env_with(Some(simctl.clone()), &missing_sock);
        let opts = base_options(dir.path());

        let Err(err) = resolve_expo_build_target(&opts, true, &env_none) else {
            panic!("expected ProjectNotFound when no simulator or USB device exists");
        };
        assert_eq!(err.code(), ErrorCode::ProjectNotFound);
        assert!(err.message().contains("no available iOS simulator"));

        let (no_inst_target, no_inst_sim) =
            resolve_expo_build_target(&opts, false, &env_none).unwrap();
        assert_eq!(no_inst_target, LinuxBuildTarget::DeviceArm64);
        assert!(no_inst_sim.is_none());

        let sock_path = dir.path().join("usbmuxd.sock");
        let server = spawn_mock_usbmuxd(&sock_path, &["00008120-USB-ONLY"]);
        let env_usb = env_with(Some(simctl), &sock_path);
        let (usb_target, usb_sim) = resolve_expo_build_target(&opts, true, &env_usb).unwrap();
        server.join().unwrap();
        assert_eq!(usb_target, LinuxBuildTarget::DeviceArm64);
        assert!(usb_sim.is_none());
    }

    #[test]
    fn should_embed_js_bundle_skips_debug_with_live_metro() {
        let mut opts = RunIosOptions {
            project_dir: PathBuf::from("/tmp/proj"),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Human,
        };
        assert!(!should_embed_js_bundle(
            &opts,
            LinuxBuildTarget::SimulatorX86_64
        ));
        assert!(!should_embed_js_bundle(
            &opts,
            LinuxBuildTarget::SimulatorArm64
        ));
        assert!(!should_embed_js_bundle(
            &opts,
            LinuxBuildTarget::DeviceArm64
        ));

        opts.bundler = BundlerPolicy::Skip;
        assert!(should_embed_js_bundle(
            &opts,
            LinuxBuildTarget::SimulatorX86_64
        ));
        assert!(should_embed_js_bundle(&opts, LinuxBuildTarget::DeviceArm64));

        opts.bundler = BundlerPolicy::Start;
        opts.configuration = BuildConfiguration::Release;
        assert!(should_embed_js_bundle(
            &opts,
            LinuxBuildTarget::SimulatorX86_64
        ));
        assert!(should_embed_js_bundle(&opts, LinuxBuildTarget::DeviceArm64));
    }

    #[cfg(unix)]
    fn write_recording_simctl(dir: &Path, inventory_json: &str, log_path: &Path) -> PathBuf {
        let inv_path = dir.join("inventory.json");
        fs::write(&inv_path, inventory_json).unwrap();
        let simctl = dir.join("simctl");
        let script = format!(
            "#!/bin/sh\nset -eu\nPATH=\"$PATH:/usr/bin:/bin\"\n\
if [ \"${{1:-}}\" = \"list\" ]; then exec cat \"{}\"; fi\n\
printf '%s\\n' \"$*\" >> \"{}\"\n\
if [ \"${{1:-}}\" = \"launch\" ]; then printf '%s: 777\\n' \"${{3:-}}\"; fi\n\
exit 0\n",
            inv_path.display(),
            log_path.display()
        );
        fs::write(&simctl, script).unwrap();
        crate::test_support::make_executable(&simctl).unwrap();
        simctl
    }

    #[cfg(unix)]
    #[test]
    fn simulator_install_invokes_before_launch_hook_between_install_and_launch() {
        let dir = TempDir::new().unwrap();
        let log_path = dir.path().join("simctl-events.log");
        let simctl = write_recording_simctl(dir.path(), SAMPLE_SIM_INVENTORY, &log_path);
        let env = env_with(Some(simctl), &dir.path().join("missing-usbmuxd.sock"));
        let opts = base_options(dir.path());
        let (_target, sim_install) = resolve_expo_build_target(&opts, true, &env).unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();

        let mut hook = |stage: LaunchStage<'_>| -> Result<(), XdevError> {
            use std::fs::OpenOptions;
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .unwrap();
            writeln!(file, "{stage:?}").unwrap();
            Ok(())
        };
        let outcome = install_and_launch_on_simulator(
            sim_install.as_ref(),
            &app_dir,
            "dev.stackflip.demo",
            &[],
            Some(&mut hook),
        )
        .unwrap();
        assert_eq!(outcome.pid, Some(777));

        let events: Vec<String> = fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(events.len(), 6);
        assert_eq!(events[0], "Installing");
        assert!(events[1].starts_with("boot "));
        assert!(events[2].starts_with("bootstatus "));
        assert!(events[3].starts_with("install "));
        assert_eq!(events[4], "Launching { bundle_id: \"dev.stackflip.demo\" }");
        assert!(events[5].starts_with("launch "));

        // Hook error prevents simctl launch from executing.
        let err_log = dir.path().join("simctl-abort.log");
        let simctl_abort = write_recording_simctl(dir.path(), SAMPLE_SIM_INVENTORY, &err_log);
        let env_abort = env_with(Some(simctl_abort), &dir.path().join("missing-usbmuxd.sock"));
        let (_t2, sim_abort) = resolve_expo_build_target(&opts, true, &env_abort).unwrap();
        let mut failing_hook = |stage: LaunchStage<'_>| -> Result<(), XdevError> {
            match stage {
                LaunchStage::Installing => Ok(()),
                LaunchStage::Launching { .. } => {
                    Err(XdevError::new(ErrorCode::IoError, "metro timed out"))
                }
            }
        };
        let err = install_and_launch_on_simulator(
            sim_abort.as_ref(),
            &app_dir,
            "dev.stackflip.demo",
            &[],
            Some(&mut failing_hook),
        )
        .expect_err("hook failure should abort before launch");
        assert_eq!(err.code(), ErrorCode::IoError);
        let aborted_events = fs::read_to_string(&err_log).unwrap();
        assert!(aborted_events.contains("install "));
        assert!(!aborted_events.contains("launch "));
    }

    #[test]
    fn does_not_substitute_a_different_simulator_architecture_for_expo_core() {
        let dir = TempDir::new().unwrap();
        let bin = dir
            .path()
            .join("ios-arm64-simulator/ExpoModulesCore.framework/ExpoModulesCore");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"arm64").unwrap();
        assert_eq!(
            locate_expo_core_slice_binary(dir.path(), LinuxBuildTarget::SimulatorArm64),
            Some(bin)
        );
        assert!(
            locate_expo_core_slice_binary(dir.path(), LinuxBuildTarget::SimulatorX86_64).is_none()
        );
        assert!(locate_expo_core_slice_binary(dir.path(), LinuxBuildTarget::DeviceArm64).is_none());
    }

    #[cfg(target_os = "linux")]
    fn find_real_node_for_test() -> Option<PathBuf> {
        let out = std::process::Command::new("node")
            .args(["-e", "process.stdout.write(process.execPath)"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!raw.is_empty()).then(|| PathBuf::from(raw))
    }

    #[cfg(target_os = "linux")]
    fn write_apple_scanner_impls(apple_dir: &Path, grouped_mode: bool) {
        let scanner_js = if grouped_mode {
            r"exports.loadModulesScanner = () => ({ scan: true });
exports.collectPackageRoots = (sr) => Object.fromEntries(Object.entries(sr).map(([k, v]) => [k, v.path]));
exports.scanExpoModulesAsync = async () => ({ modules: [{ name: 'DemoModule' }] });
exports.groupScannedModules = () => { throw new Error('legacy groupScannedModules should not be called'); };
exports.groupScannedPackageClasses = () => ({
  modules: { 'demo-mod': [{ name: 'DemoModule' }] },
  sharedObjects: { 'demo-mod': [{ name: 'DemoShared' }] },
  views: { 'demo-mod': [{ name: 'DemoView' }] },
});
"
        } else {
            r"exports.loadModulesScanner = () => ({ scan: true });
exports.collectPackageRoots = (sr) => Object.fromEntries(Object.entries(sr).map(([k, v]) => [k, v.path]));
exports.scanExpoModulesAsync = async () => ({ modules: [{ name: 'LegacyDemoModule' }] });
exports.groupScannedModules = () => ({ 'demo-mod': [{ name: 'LegacyDemoModule' }] });
"
        };
        let apple_js = if grouped_mode {
            r"exports.resolveModuleAsync = async (pkg, _rev, extraOutput) => {
  const mods = extraOutput.scannedModules.modules[pkg] ?? [];
  const shared = extraOutput.scannedModules.sharedObjects[pkg] ?? [];
  const views = extraOutput.scannedModules.views[pkg] ?? [];
  return { packageName: pkg, expoModules: mods.map((m) => m.name), expoSharedObjects: shared.map((s) => s.name), expoViews: views.map((v) => v.name) };
};
"
        } else {
            r"exports.resolveModuleAsync = async (pkg, _rev, extraOutput) => {
  const mods = extraOutput.scannedModules[pkg] ?? [];
  return { packageName: pkg, modules: mods.map((m) => m.name) };
};
"
        };
        fs::write(apple_dir.join("moduleScanner.js"), scanner_js).unwrap();
        fs::write(apple_dir.join("apple.js"), apple_js).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn write_autolinking_scanner_fixture(project_root: &Path, grouped_mode: bool) {
        let nm = project_root.join("node_modules");
        let autolinking_build = nm.join("expo-modules-autolinking/build");
        let apple_dir = autolinking_build.join("platforms/apple");
        fs::create_dir_all(nm.join("expo")).unwrap();
        fs::create_dir_all(nm.join("expo-modules-core")).unwrap();
        fs::create_dir_all(autolinking_build.join("commands")).unwrap();
        fs::create_dir_all(autolinking_build.join("autolinking")).unwrap();
        fs::create_dir_all(&apple_dir).unwrap();
        fs::write(
            nm.join("expo/package.json"),
            r#"{"name":"expo","version":"58.0.0"}"#,
        )
        .unwrap();
        fs::write(
            nm.join("expo-modules-autolinking/package.json"),
            r#"{"name":"expo-modules-autolinking","version":"58.0.0"}"#,
        )
        .unwrap();
        fs::write(
            autolinking_build.join("commands/autolinkingOptions.js"),
            "exports.createAutolinkingOptionsLoader = () => ({ getPlatformOptions: async () => ({ flags: {} }) });\n",
        )
        .unwrap();
        fs::write(
            autolinking_build.join("autolinking/findModules.js"),
            r"const path = require('path');
exports.findModulesAsync = async ({ appRoot }) => ({
  'expo-modules-core': { path: path.join(appRoot, 'node_modules/expo-modules-core'), version: '58.0.0' },
  'demo-mod': { path: path.join(appRoot, 'node_modules/demo-mod'), version: '1.0.0' },
});
",
        )
        .unwrap();
        fs::write(
            autolinking_build.join("autolinking/generatePackageList.js"),
            "const fs = require('fs');\nexports.generateModulesProviderAsync = async (modules, opts) => { fs.writeFileSync(opts.targetPath, JSON.stringify(modules)); };\n",
        )
        .unwrap();
        write_apple_scanner_impls(&apple_dir, grouped_mode);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn expo_provider_script_supports_grouped_and_legacy_module_scanners() {
        let Some(node_bin) = find_real_node_for_test() else {
            return;
        };
        let manifest = ExpoAutolinkingManifest {
            modules: vec![xdev_core::autolinking::ExpoModuleEntry {
                package_name: "demo-mod".to_owned(),
                package_version: "1.0.0".to_owned(),
                pods: Vec::new(),
                swift_module_names: Vec::new(),
                debug_only: false,
                modules: Vec::new(),
                app_delegate_subscribers: Vec::new(),
                react_delegate_handlers: Vec::new(),
            }],
        };

        let dir = TempDir::new().unwrap();
        for (name, grouped_mode, expected_token) in [
            ("legacy-58", false, "LegacyDemoModule"),
            ("grouped-58-plus", true, "DemoShared"),
        ] {
            let proj = dir.path().join(name);
            let codegen_dir = dir.path().join(format!("{name}-out"));
            fs::create_dir_all(&proj).unwrap();
            fs::create_dir_all(&codegen_dir).unwrap();
            write_autolinking_scanner_fixture(&proj, grouped_mode);
            run_linux_expo_provider_gen(&node_bin, &proj, &codegen_dir, &manifest).unwrap();
            let written =
                fs::read_to_string(codegen_dir.join("ExpoModulesProvider.swift")).unwrap();
            assert!(written.contains(expected_token), "{name}: {written}");
        }
    }

    #[cfg(unix)]
    fn setup_mock_expo_codegen_fixture(
        root: &Path,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let proj = root.join("demo");
        let expo_root = proj.join("node_modules/expo");
        let rn_root = proj.join("node_modules/react-native");
        let al_bin = proj.join("node_modules/expo-modules-autolinking/bin");
        let rn_scripts = rn_root.join("scripts");
        fs::create_dir_all(&expo_root).unwrap();
        fs::create_dir_all(&al_bin).unwrap();
        fs::create_dir_all(&rn_scripts).unwrap();
        fs::write(
            proj.join("package.json"),
            r#"{"name":"demo","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(
            expo_root.join("package.json"),
            r#"{"name":"expo","version":"58.0.0"}"#,
        )
        .unwrap();
        fs::write(
            rn_root.join("package.json"),
            r#"{"name":"react-native","version":"0.88.2"}"#,
        )
        .unwrap();
        fs::write(
            proj.join("node_modules/expo-modules-autolinking/package.json"),
            r#"{"name":"expo-modules-autolinking","version":"58.0.0"}"#,
        )
        .unwrap();
        fs::write(al_bin.join("expo-modules-autolinking.js"), "// stub\n").unwrap();
        fs::write(
            rn_scripts.join("generate-codegen-artifacts.js"),
            "// stub\n",
        )
        .unwrap();
        let log_path = root.join("node.log");
        let mock_node = root.join("mock-node");
        let quoted_log = log_path.to_string_lossy().replace('\'', "'\\''");
        let script = [
            "#!/bin/sh",
            "set -eu",
            &format!("printf '%s\\n' \"$*\" >> '{quoted_log}'"),
            "if [ \"${1:-}\" = \"-e\" ]; then",
            "  if [ \"$#\" -ge 4 ]; then",
            "    printf '%s\\n' '// generated provider' > \"$4\"",
            "  fi",
            "  exit 0",
            "fi",
            "case \"$*\" in",
            r#"  *' export:embed '*) cp screen.js "$8" ;;"#,
            "  *' resolve '*) printf '%s\\n' '{\"modules\":[]}' ;;",
            "  *' react-native-config '*) printf '%s\\n' '{\"dependencies\":{}}' ;;",
            "  *'generate-codegen-artifacts.js'*) mkdir -p -- \"$7/build/generated/ios\" ;;",
            "esac",
            "",
        ]
        .join("\n");
        fs::write(&mock_node, script).unwrap();
        crate::test_support::make_executable(&mock_node).unwrap();
        (proj, expo_root, rn_root, mock_node, log_path)
    }

    #[cfg(unix)]
    fn codegen_test_opts(project_dir: PathBuf) -> RunIosOptions {
        RunIosOptions {
            project_dir,
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: DEFAULT_METRO_PORT,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: BuildCachePolicy::Reuse,
            install: InstallPolicy::SkipInstall,
            bundler: BundlerPolicy::Start,
            rebundle: RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Json,
        }
    }

    #[test]
    fn expo_jsi_framework_is_synced_because_later_builds_only_check_that_it_exists() {
        let dir = TempDir::new().unwrap();
        let pkg_dir = SafeOutputRoot::open_or_create(&dir.path().join("pkg")).unwrap();
        let products = dir.path().join("products");
        let public = pkg_dir
            .path()
            .join("Sources/ExpoModulesJSI-Cxx/include/Public");
        let swiftmodule = products.join("ExpoModulesJSI.swiftmodule");
        fs::create_dir_all(&public).unwrap();
        fs::create_dir_all(&swiftmodule).unwrap();
        fs::write(products.join("libExpoModulesJSI.dylib"), "dylib").unwrap();
        fs::write(public.join("NativeState.h"), "#pragma once\n").unwrap();
        fs::write(swiftmodule.join("arm64.swiftdoc"), "doc").unwrap();

        let before = xdev_core::overlay::staged_files_synced();
        package_expo_jsi_xcframework(
            &pkg_dir,
            &products,
            "Debug-iphoneos",
            &dir.path().join("ExpoModulesJSI.xcframework"),
            LinuxBuildTarget::DeviceArm64,
        )
        .unwrap();
        // The dylib, header, Swift module, module map and both property lists.
        assert_eq!(xdev_core::overlay::staged_files_synced(), before + 6);
    }

    #[cfg(unix)]
    #[test]
    fn standalone_debug_reuses_codegen_but_exports_javascript_again() {
        let dir = TempDir::new().unwrap();
        let (proj, expo, rn, node, log) = setup_mock_expo_codegen_fixture(dir.path());
        let root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let screen = proj.join("screen.js");
        let mut opts = codegen_test_opts(proj);
        opts.bundler = BundlerPolicy::Skip;
        let prepare = |options: &RunIosOptions| {
            prepare_js_and_codegen(
                &node,
                &root,
                &expo,
                &rn,
                options,
                true,
                &EnvSnapshot::default(),
            )
            .unwrap()
        };
        fs::write(&screen, "first").unwrap();
        let cold = prepare(&opts);
        assert_eq!(fs::read_to_string(cold.js_bundle_path).unwrap(), "first");
        assert!(
            fs::read_to_string(&log)
                .unwrap()
                .contains("generate-codegen-artifacts.js")
        );

        fs::write(&log, "").unwrap();
        fs::write(&screen, "second").unwrap();
        let warm = prepare(&opts);
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("export:embed"));
        assert!(!calls.contains("generate-codegen-artifacts.js"));
        assert!(!calls.contains("react-native-config"));
        assert_eq!(fs::read_to_string(warm.js_bundle_path).unwrap(), "second");

        opts.build_cache = BuildCachePolicy::Bypass;
        prepare(&opts);
        assert!(
            fs::read_to_string(&log)
                .unwrap()
                .contains("generate-codegen-artifacts.js")
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_js_and_codegen_reuses_codegen_stamp_and_honors_bypass() {
        let dir = TempDir::new().unwrap();
        let (proj, expo_root, rn_root, mock_node, log_path) =
            setup_mock_expo_codegen_fixture(dir.path());
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let mut opts = codegen_test_opts(proj);
        let env = EnvSnapshot::default();

        // Cold run invokes Node autolinking + codegen + provider gen.
        let cold = prepare_js_and_codegen(
            &mock_node,
            &build_root,
            &expo_root,
            &rn_root,
            &opts,
            false,
            &env,
        )
        .unwrap();
        assert!(cold.codegen_dir.join("ExpoModulesProvider.swift").is_file());
        let cold_count = fs::read_to_string(&log_path).unwrap().lines().count();
        assert!(cold_count >= 4, "expected >=4 node calls, got {cold_count}");

        // Warm run reuses codegen stamp with ZERO node invocations!
        fs::write(&log_path, "").unwrap();
        let warm = prepare_js_and_codegen(
            &mock_node,
            &build_root,
            &expo_root,
            &rn_root,
            &opts,
            false,
            &env,
        )
        .unwrap();
        assert_eq!(warm.expo_manifest, cold.expo_manifest);
        assert_eq!(warm.rn_manifest, cold.rn_manifest);
        assert_eq!(fs::read_to_string(&log_path).unwrap().trim(), "");

        // --no-build-cache bypasses the codegen skip fast-path.
        opts.build_cache = BuildCachePolicy::Bypass;
        let _bypassed = prepare_js_and_codegen(
            &mock_node,
            &build_root,
            &expo_root,
            &rn_root,
            &opts,
            false,
            &env,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&log_path).unwrap().lines().count(),
            cold_count
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_ios_prebuild_omits_no_clean_for_older_expo_clis_and_skips_existing_ios() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        let bin_dir = proj.join("node_modules/.bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let log_path = dir.path().join("expo-args.log");
        let mock_expo = bin_dir.join("expo");
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"--no-clean\" ]; then exit 1; fi\ndone\nprintf '%s\\n' \"$*\" >> '{}'\nmkdir -p ios\n",
            log_path.display()
        );
        fs::write(&mock_expo, script).unwrap();
        crate::test_support::make_executable(&mock_expo).unwrap();

        ensure_ios_prebuild(Path::new("/usr/bin/node"), &proj, &proj).unwrap();
        assert!(proj.join("ios").is_dir());
        let logged = fs::read_to_string(&log_path).unwrap();
        assert_eq!(logged.lines().count(), 1);
        assert!(logged.contains("prebuild"));
        assert!(logged.contains("--platform ios"));
        assert!(logged.contains("--no-install"));
        assert!(!logged.contains("--no-clean"));

        ensure_ios_prebuild(Path::new("/usr/bin/node"), &proj, &proj).unwrap();
        assert_eq!(fs::read_to_string(&log_path).unwrap(), logged);
    }

    #[cfg(unix)]
    #[test]
    fn verified_expo_app_is_cached_before_a_failing_device_install() {
        let dir = TempDir::new().unwrap();
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let app_root = build_root.open_subdir(Path::new("app")).unwrap();
        let built = app_root.path().join("xtool/Demo.app");
        fs::create_dir_all(&built).unwrap();
        fs::write(
            built.join("Info.plist"),
            "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.demo</string></dict></plist>",
        )
        .unwrap();
        let macho = [
            0xfeed_facf_u32,
            0x0100_000c,
            0,
            2,
            1,
            24,
            0,
            0,
            0x32,
            24,
            2,
            18 << 16,
            26 << 16,
            0,
        ];
        let macho: Vec<u8> = macho.into_iter().flat_map(u32::to_le_bytes).collect();
        fs::write(built.join("Demo"), macho).unwrap();
        let xtool = dir.path().join("xtool");
        fs::write(
            &xtool,
            "#!/bin/sh\necho 'Error: the device is locked' >&2\nexit 1\n",
        )
        .unwrap();
        crate::test_support::make_executable(&xtool).unwrap();

        let mut options = base_options(dir.path());
        options.device = DeviceSelector::Named("USB-1".to_owned());
        let cache_path = build_root.path().join("fingerprint-cache.json");
        let mut cache = NativeBuildCache::default();
        let env = EnvSnapshot::default();
        let err = verify_and_install_built_app(
            &options,
            &build_root,
            &app_root,
            "Demo",
            "dev.demo",
            LinuxBuildTarget::DeviceArm64,
            None,
            BuildCacheSlot {
                cache: &mut cache,
                cache_path: &cache_path,
                fingerprint: "0123456789abcdef",
            },
            XtoolInstallContext::new(&xtool, "", &env).with_build_root(build_root.path()),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            err.hint().unwrap().contains(
                "Build is cached (fingerprint 01234567). Re-running `xdev run:ios -d` will skip the build."
            ),
            "{err}"
        );
        let saved = NativeBuildCache::load_or_empty(&cache_path).unwrap();
        let entry = saved.lookup_valid("0123456789abcdef").unwrap();
        assert_eq!(entry.app_name, "Demo");
        assert!(!entry.signed);
    }

    #[cfg(unix)]
    const DEV_CLIENT_PROVIDER: &str = "import ExpoModulesCore
  public override func getAppDelegateSubscribers() -> [ExpoAppDelegateSubscriber.Type] {
    return [
      ExpoDevLauncherAppDelegateSubscriber.self
    ]
  }
";

    /// Project with an SDK 54 dev launcher, which ignores the default launcher URL.
    #[cfg(unix)]
    fn setup_sdk_54_dev_client(root: &Path) -> (RunIosOptions, PreparedJsAndCodegen) {
        let proj = root.join("demo");
        let launcher = proj.join("node_modules/expo-dev-launcher");
        fs::create_dir_all(launcher.join("ios")).unwrap();
        fs::write(launcher.join("package.json"), "{}").unwrap();
        fs::write(
            launcher.join("ios/EXDevLauncherController.m"),
            "[self navigateToLauncher];",
        )
        .unwrap();
        fs::create_dir_all(proj.join("ios/Demo")).unwrap();
        fs::write(proj.join("ios/Demo/AppDelegate.swift"), "// app").unwrap();
        let codegen_dir = root.join("build/codegen");
        fs::create_dir_all(&codegen_dir).unwrap();
        fs::write(
            codegen_dir.join("ExpoModulesProvider.swift"),
            DEV_CLIENT_PROVIDER,
        )
        .unwrap();
        let expo_manifest = parse_expo_autolinking(
            serde_json::json!({ "modules": [{
                "packageName": "expo-dev-launcher",
                "packageVersion": "6.0.13",
                "pods": [{ "podName": "expo-dev-launcher", "podspecDir": launcher }]
            }] })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let js_stage = PreparedJsAndCodegen {
            expo_manifest,
            rn_manifest: RnAutolinkingManifest::default(),
            codegen_dir,
            js_bundle_path: root.join("build/main.jsbundle"),
            bundle_assets_dir: root.join("build/bundle-assets"),
            js_entry_path: None,
        };
        (codegen_test_opts(proj), js_stage)
    }

    #[cfg(unix)]
    #[test]
    fn stages_autoconnect_for_debug_and_removes_it_for_embedded_builds() {
        let dir = TempDir::new().unwrap();
        let (mut opts, js_stage) = setup_sdk_54_dev_client(dir.path());
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("build/app")).unwrap();
        let app_src = opts.project_dir.join("ios/Demo");
        let sources = app_root.path().join("Sources/Demo");
        let stage = |opts: &RunIosOptions| {
            let target = LinuxBuildTarget::DeviceArm64;
            copy_app_swift_sources(
                &app_root,
                &app_src,
                "Demo",
                "dev.demo.app",
                opts,
                target,
                &js_stage,
            )
            .unwrap()
        };
        let provider = || fs::read_to_string(sources.join("ExpoModulesProvider.swift")).unwrap();
        let subscriber = sources.join("XdevDevLauncherAutoConnect.swift");

        for (configuration, bundler) in [
            (BuildConfiguration::Release, BundlerPolicy::Start),
            (BuildConfiguration::Debug, BundlerPolicy::Skip),
        ] {
            opts.configuration = BuildConfiguration::Debug;
            opts.bundler = BundlerPolicy::Start;
            assert!(stage(&opts));
            assert!(subscriber.is_file());
            assert!(provider().contains("XdevDevLauncherAutoConnectSubscriber.self"));

            opts.configuration = configuration;
            opts.bundler = bundler;
            assert!(!stage(&opts));
            assert!(!subscriber.exists());
            assert_eq!(provider(), DEV_CLIENT_PROVIDER);
        }
        // Inputs stay untouched (ADR-002).
        assert_eq!(fs::read_dir(&app_src).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(js_stage.codegen_dir.join("ExpoModulesProvider.swift")).unwrap(),
            DEV_CLIENT_PROVIDER
        );
    }

    /// Cached device bundle with a binary `Info.plist`, optionally carrying the auto-connect marker.
    #[cfg(unix)]
    fn write_cached_dev_client(
        build_dir: &Path,
        autoconnect: Option<bool>,
        digest: Option<&str>,
    ) -> CachedBuildEntry {
        let app_bundle_path = cache_app_path(build_dir, "abc", "Demo").unwrap();
        fs::create_dir_all(&app_bundle_path).unwrap();
        let macho: Vec<u8> = [
            0xfeed_facf_u32,
            0x0100_000c,
            0,
            2,
            1,
            24,
            0,
            0,
            0x32,
            24,
            2,
            18 << 16,
            26 << 16,
            0,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        fs::write(app_bundle_path.join("Demo"), macho).unwrap();
        let mut info = Dictionary::new();
        info.insert("CFBundleExecutable".to_owned(), "Demo".into());
        if let Some(value) = autoconnect {
            info.insert(
                "XDEV_DEV_LAUNCHER_AUTOCONNECT".to_owned(),
                Value::Boolean(value),
            );
        }
        if let Some(value) = digest {
            info.insert(
                "XDEV_DEV_LAUNCHER_AUTOCONNECT_SHA".to_owned(),
                Value::String(value.to_owned()),
            );
        }
        Value::Dictionary(info)
            .to_file_binary(app_bundle_path.join("Info.plist"))
            .unwrap();
        CachedBuildEntry {
            fingerprint: "abc".to_owned(),
            app_name: "Demo".to_owned(),
            bundle_identifier: "dev.demo".to_owned(),
            app_bundle_path,
            signed: false,
        }
    }

    #[cfg(unix)]
    #[test]
    fn cached_dev_client_without_autoconnect_is_rebuilt_only_when_it_is_needed() {
        let dir = TempDir::new().unwrap();
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let (mut opts, js_stage) = setup_sdk_54_dev_client(dir.path());
        let current_digest = crate::expo_dev_launcher_autoconnect::autoconnect_source_digest();
        let matches = |opts: &RunIosOptions, marker: Option<bool>, digest: Option<&str>| {
            let hit = write_cached_dev_client(build_root.path(), marker, digest);
            let target = LinuxBuildTarget::DeviceArm64;
            expo_cache_matches(&hit, build_root.path(), opts, target, None, None)
        };
        // Without a codegen record there is no known dev launcher.
        assert!(matches(&opts, None, None));

        let record = CodegenCacheRecord::new(
            CodegenTargetKind::Expo,
            "stamp".to_owned(),
            js_stage.rn_manifest,
            Some(js_stage.expo_manifest),
            None,
        );
        store_codegen_cache(&build_root, &record).unwrap();
        assert!(!matches(&opts, None, None));
        assert!(!matches(&opts, Some(false), Some(&current_digest)));
        assert!(!matches(&opts, Some(true), None));
        assert!(!matches(&opts, Some(true), Some("0000000000000000")));
        assert!(matches(&opts, Some(true), Some(&current_digest)));

        opts.bundler = BundlerPolicy::Skip;
        assert!(matches(&opts, None, None));

        opts.bundler = BundlerPolicy::Start;
        let controller = opts
            .project_dir
            .join("node_modules/expo-dev-launcher/ios/EXDevLauncherController.m");
        fs::write(controller, "@\"DEV_CLIENT_DEFAULT_LAUNCHER_URL\"").unwrap();
        assert!(matches(&opts, None, None));
    }
}
