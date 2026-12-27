//! Stage 3 bare React Native and `react-native-nitro-modules` (`nitrogen`) Linux build engine.
//!
//! Supports pure React Native iOS apps without Expo (`ios/<App>.xcodeproj`, `react-native config`,
//! React Native codegen, Maven XCFrameworks, `SafeOutputRoot` Header Overlays, `xtool dev build`,
//! Native Fingerprint caching, Mach-O `@rpath` + Fabric Link Verification Gates) and encapsulates
//! the Swift 6.4 Nitro/MMKV v4 interop pattern proven on `music-app`:
//! splitting `<Module>_Cxx` -> `<Module>` (Swift with `-cxx-interoperability-mode=default`) ->
//! `<Module>Registration` (C++/ObjC++ reading `SwiftInterop/<Module>-Swift.h` with `__OBJC__`
//! hidden so Clang does not hit Swift 6.4's recursive `Optional` template crash).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use xdev_core::autolinking::{RnAutolinkingManifest, parse_rn_autolinking};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, FingerprintContext, NativeBuildCache, compute_native_fingerprint,
};
use xdev_core::macho::{FabricAuditReport, RpathAuditReport, verify_fabric_components};
use xdev_core::model::{
    BuildConfiguration, BundlerPolicy, OutputFormat, ProjectKind, RunIosOptions,
};
use xdev_core::overlay::{
    ReactHeaderLayout, SafeOutputRoot, prepare_react_header_bridge_with_rn_root, relative_path,
    render_app_package_swift_with_linker_flags, render_xtool_yml, write_swift_interop_headers,
};
use xdev_core::plist_util::{
    prepare_ios_info_plist_with_launch_storyboard, stamp_ios_sdk_info_plist,
};

use crate::artifacts::{
    fetch_maven_artifact_set_with_progress, maven_artifact_urls_with_base, resolve_hermes_version,
    resolve_maven_base_url,
};
use crate::build_cache::{BuildCacheSlot, lookup_build, wants_install};
use crate::build_common::{
    BeforeLaunchHook, BuildPhaseTimings, DiscoveredIosTarget, LinuxBuildTarget, SimInstallTarget,
    SimLaunchOutcome, artifact_fetch_policy, cache_app_path, cache_matches_live_metro_policy,
    cache_matches_target, can_reuse_codegen, capture_checked_cmd, configured_subdir,
    copy_app_bundle_to, copy_root_swift_if_needed, discover_configured_target, emit_build_phase,
    finalize_app_bundle_info_plist, install_and_launch_app_in_context,
    install_and_launch_on_simulator, lock_build, prepare_simulator_app_bundle, require_bundle,
    reset_generated, resolve_build_root, resolve_cache_base,
    resolve_default_packager_host_for_target, resolve_node_package_root, resolve_shared_cache_dir,
    resolve_shared_frameworks_dir, run_checked_cmd, run_xtool_build_for_triple_with_output,
    should_embed_js_bundle, verify_rpath_for_target,
    write_app_package_swift_and_invalidate_resolved,
};
use crate::codegen_cache::{
    CodegenCacheRecord, CodegenStampInput, CodegenTargetKind, compute_codegen_input_stamp,
    reset_codegen, store_codegen_cache, try_load_valid_codegen_cache,
};
use crate::darwin_tools::{SwiftToolPathOptions, build_swift_tool_path_with_options};
use crate::expo_resources::{
    extract_launch_storyboard_name, list_staged_resource_entries, stage_asset_catalogs,
    stage_launch_storyboards,
};
use crate::expo_targets::{
    BuildContext, CoreFrameworkPaths, GeneratedTargetSet, RELEASE_DEFINE,
    append_staged_pod_resource_bundles, collect_header_dirs, deduplicate_remote_package_clauses,
    prepare_codegen_targets, prepare_rn_library_targets, propagate_swift_bridge_flags,
    release_swift_flags,
};
use crate::hermes::{BundleOutput, export_and_compile};
use crate::metro::{MetroReadinessInfo, inspect_metro_readiness};
use crate::rn_spm::{StagedRnSwiftpm, discover_rn_swiftpm_packages, stage_rn_swiftpm_workspace};
use crate::toolchain::{EnvSnapshot, ToolchainProbe, resolve_js_runtime};
use crate::xtool_install::XtoolInstallContext;
use crate::xtool_preflight::resolve_checked_build_target;

/// Structured report emitted after a Stage 3 bare React Native Linux build.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BareRnBuildReport {
    /// Target iOS application name.
    pub app_name: String,
    /// Target iOS bundle identifier.
    pub bundle_identifier: String,
    /// Path to the built `.app` bundle.
    pub app_bundle_path: PathBuf,
    /// Deterministic Native Fingerprint SHA-256 hex digest.
    pub fingerprint: String,
    /// True when a valid cached `.app` was reused without running SwiftPM.
    pub cache_hit: bool,
    /// Nitrogen-enabled native modules whose Swift 6.4 `__OBJC__` interop bridges were staged.
    pub nitro_modules: Vec<String>,
    /// Verified `@rpath` Link Verification Gate report.
    pub rpath_audit: RpathAuditReport,
    /// Verified Fabric component class Link Verification Gate report.
    pub fabric_audit: Option<FabricAuditReport>,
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

/// Planned three-stage SwiftPM target triple for a Nitrogen-backed React Native module.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NitroModuleTargetPlan {
    /// Logical module name (for example `NitroMmkv`).
    pub module_name: String,
    /// C++ core target name (`<Module>_Cxx`).
    pub cxx_target: String,
    /// Swift target name (`<Module>`).
    pub swift_target: String,
    /// Post-Swift registration target name (`<Module>Registration`).
    pub registration_target: String,
    /// Path to generated Swift 6.4 `__OBJC__`-guarded interop header.
    pub interop_header_alias: String,
}

/// Plans and writes the Swift 6.4 `__OBJC__`-guarded interop bridge for a Nitrogen React Native
/// module strictly inside `app_root`.
///
/// # Errors
///
/// Returns [`XdevError`] if writing the interop header inside `app_root` fails.
pub fn prepare_nitro_module_interop(
    app_root: &SafeOutputRoot,
    module_name: &str,
) -> Result<NitroModuleTargetPlan, XdevError> {
    prepare_nitro_module_interop_for_platform(app_root, module_name, "iphoneos")
}

/// Plans and writes the Swift 6.4 `__OBJC__`-guarded interop bridge for a Nitrogen React Native
/// module targeting `platform_dir_suffix` (`iphoneos` or `iphonesimulator`) strictly inside
/// `app_root`.
///
/// # Errors
///
/// Returns [`XdevError`] if writing the interop header inside `app_root` fails.
pub fn prepare_nitro_module_interop_for_platform(
    app_root: &SafeOutputRoot,
    module_name: &str,
    platform_dir_suffix: &str,
) -> Result<NitroModuleTargetPlan, XdevError> {
    let generated_dir = format!("GeneratedModuleMaps-{platform_dir_suffix}");
    let derived_header = app_root
        .path()
        .join(".build/out/Intermediates.noindex")
        .join(generated_dir)
        .join(format!("{module_name}-Swift.h"));
    let swift_interop_dir = app_root.path().join("Headers/SwiftInterop");
    let alias = format!("{module_name}-Swift.h");

    write_swift_interop_headers(
        app_root,
        &swift_interop_dir,
        &derived_header,
        std::slice::from_ref(&alias),
        true,
    )?;

    Ok(NitroModuleTargetPlan {
        module_name: module_name.to_owned(),
        cxx_target: format!("{module_name}_Cxx"),
        swift_target: module_name.to_owned(),
        registration_target: format!("{module_name}Registration"),
        interop_header_alias: alias,
    })
}

/// Returns `true` when `pkg_root` contains generated Nitrogen iOS/shared C++ bridge files.
#[must_use]
pub fn has_nitrogen_generated_ios(pkg_root: &Path) -> bool {
    pkg_root.join("nitrogen/generated/ios").is_dir()
        || pkg_root.join("nitrogen/generated/apple").is_dir()
}

/// Returns `true` when `rel_path` belongs to the post-Swift Nitrogen registration phase
/// (which imports `<Module>-Swift.h` and must compile in `<Module>Registration`).
#[must_use]
pub fn is_nitrogen_registration_source(rel_path: &str) -> bool {
    rel_path.ends_with("-Swift-Cxx-Bridge.cpp")
        || rel_path.contains("SpecSwift.cpp")
        || rel_path.ends_with("Autolinking.mm")
}

/// Runs the Stage 3 Linux bare React Native (+ Nitro Modules) build and install pipeline.
///
/// # Errors
///
/// Returns [`XdevError`] if required tools, `react-native`, `ios/` metadata, compilation, or
/// pure-Rust Mach-O Link Verification Gates fail.
pub fn run_linux_bare_rn_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<BareRnBuildReport, XdevError> {
    run_linux_bare_rn_build_with_hook(options, probe, env, None)
}

fn open_bare_rn_build_dirs(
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

struct BareRnToolchain<'a> {
    swift_bin: &'a Path,
    swift_cpp_inc: &'a Path,
    ruby_bin: Option<&'a Path>,
    node_bin: &'a Path,
    existing_path: &'a str,
    xdev_exe: Option<&'a Path>,
    darwin_sdk_root: Option<&'a Path>,
    darwin_sdk_version: Option<&'a str>,
    cache_base: Option<PathBuf>,
    xtool_version: Option<&'a str>,
}

struct StagedBareRnPackage {
    nitro_modules: Vec<String>,
    swift_objc_guard_dir: Option<PathBuf>,
}

fn build_bare_rn_swift_path(
    build_root: &SafeOutputRoot,
    toolchain: &BareRnToolchain<'_>,
    swift_objc_guard_dir: Option<&Path>,
) -> Result<String, XdevError> {
    build_swift_tool_path_with_options(
        build_root,
        &SwiftToolPathOptions {
            swift_bin: toolchain.swift_bin,
            existing_path: toolchain.existing_path,
            xdev_exe: toolchain.xdev_exe,
            darwin_sdk_root: toolchain.darwin_sdk_root,
            swift_cpp_include: Some(toolchain.swift_cpp_inc),
            swift_objc_guard_dir,
            wrapper_subdir: "bare-rn",
            cache_base: toolchain.cache_base.as_deref(),
        },
    )
}

/// Runs the Stage 3 Linux bare RN build and invokes `before_launch` right before app launch.
///
/// # Errors
///
/// Returns [`XdevError`] if required tools, `react-native`, `ios/` metadata, compilation,
/// `before_launch`, or pure-Rust Mach-O Link Verification Gates fail.
pub fn run_linux_bare_rn_build_with_hook(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<BareRnBuildReport, XdevError> {
    let (swift_bin, swift_cpp_inc, xtool_bin, node_bin) = require_bare_rn_tools(probe)?;
    let mut timings = BuildPhaseTimings::new();
    let (build_root, cache_dir, frameworks_dir, fp_cache_path) =
        open_bare_rn_build_dirs(&options.project_dir, env)?;
    let should_install = wants_install(options);
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    let packager_host = resolve_default_packager_host_for_target(
        options.configuration,
        options.bundler,
        target,
        env,
    );
    let _lock = lock_build(&build_root)?;
    let mut fp_cache = NativeBuildCache::load_or_empty(&fp_cache_path)?;
    let toolchain = build_bare_rn_toolchain(swift_bin, swift_cpp_inc, &node_bin, probe, env);
    let swift_path = build_bare_rn_swift_path(&build_root, &toolchain, None)?;
    let installer = XtoolInstallContext::new(xtool_bin, &swift_path, env)
        .with_build_root(build_root.path())
        .with_xtool_version(toolchain.xtool_version);
    let found = lookup_build(
        options,
        &fp_cache,
        build_root.path(),
        toolchain.xtool_version,
        &|xtool_version| {
            let host = packager_host.clone();
            compute_bare_rn_fingerprint(options, probe, target, host, xtool_version)
        },
        &|hit| {
            let sdk = toolchain.darwin_sdk_version;
            bare_rn_cache_matches(hit, build_root.path(), options, target, sdk)
        },
    )?;
    if let Some(hit) = &found.hit {
        let t_pkg = Instant::now();
        let report = reuse_cached_bare_rn_build(
            options,
            hit,
            target,
            sim_install.as_ref(),
            installer,
            should_install,
            before_launch,
        )?;
        timings.package = t_pkg.elapsed();
        timings.emit_if_human(options.output_format);
        return Ok(report);
    }

    target.emit_linker_note(options.output_format, &mut std::io::stderr());
    build_and_record_bare_rn(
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
        target,
        sim_install.as_ref(),
        packager_host.as_deref(),
        &toolchain,
        installer,
        should_install,
        before_launch,
        &mut timings,
    )
}

fn build_bare_rn_toolchain<'a>(
    swift_bin: &'a Path,
    swift_cpp_inc: &'a Path,
    node_bin: &'a Path,
    probe: &'a ToolchainProbe,
    env: &'a EnvSnapshot,
) -> BareRnToolchain<'a> {
    BareRnToolchain {
        swift_bin,
        swift_cpp_inc,
        ruby_bin: probe.ruby_bin.as_deref(),
        node_bin,
        existing_path: &env.path,
        xdev_exe: env.xdev_exe.as_deref(),
        darwin_sdk_root: probe.darwin_sdk.as_ref().map(|s| s.bundle_root.as_path()),
        darwin_sdk_version: probe.darwin_sdk.as_ref().map(|s| s.sdk_version.as_str()),
        cache_base: resolve_cache_base(env),
        xtool_version: probe.xtool_version.as_deref(),
    }
}

fn bare_rn_cache_matches(
    hit: &CachedBuildEntry,
    build_dir: &Path,
    options: &RunIosOptions,
    target: LinuxBuildTarget,
    expected_sdk_version: Option<&str>,
) -> bool {
    cache_matches_target(hit, build_dir, target, expected_sdk_version, true)
        && cache_matches_live_metro_policy(
            &hit.app_bundle_path,
            should_embed_js_bundle(options, target),
            None,
        )
}

fn prepare_bare_rn_codegen(
    options: &RunIosOptions,
    build_root: &SafeOutputRoot,
    node_bin: &Path,
    rn_root: &Path,
) -> Result<(RnAutolinkingManifest, PathBuf), XdevError> {
    let codegen_dir = build_root.path().join("codegen");
    let stamp = compute_codegen_input_stamp(&CodegenStampInput {
        project_dir: &options.project_dir,
        kind: CodegenTargetKind::BareReactNative,
        rn_root,
        expo_root: None,
        excludes: &[],
    });
    if can_reuse_codegen(options)
        && let Some(hit) = try_load_valid_codegen_cache(
            build_root,
            &codegen_dir,
            CodegenTargetKind::BareReactNative,
            &stamp,
        )
    {
        emit_build_phase(
            options.output_format,
            "[1/4] Reusing cached React Native codegen and autolinking...",
        );
        return Ok((hit.rn_manifest, codegen_dir));
    }

    emit_build_phase(
        options.output_format,
        "[1/4] Preparing React Native codegen and autolinking...",
    );
    let (rn_manifest, rn_raw) = run_rn_cli_config(node_bin, &options.project_dir)?;
    reset_codegen(build_root)?;
    run_bare_rn_codegen(
        node_bin,
        &options.project_dir,
        rn_root,
        &codegen_dir,
        &rn_raw,
    )?;
    let record = CodegenCacheRecord::new(
        CodegenTargetKind::BareReactNative,
        stamp,
        rn_manifest.clone(),
        None,
        None,
    );
    store_codegen_cache(build_root, &record)?;
    Ok((rn_manifest, codegen_dir))
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs bare RN preparation, Maven fetch, and SwiftPM build under 70 lines"
)]
fn build_and_record_bare_rn(
    options: &RunIosOptions,
    env: &EnvSnapshot,
    build_root: &SafeOutputRoot,
    cache_dir: &Path,
    frameworks_dir: &Path,
    slot: BuildCacheSlot<'_>,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    packager_host: Option<&str>,
    toolchain: &BareRnToolchain<'_>,
    installer: XtoolInstallContext<'_>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
    timings: &mut BuildPhaseTimings,
) -> Result<BareRnBuildReport, XdevError> {
    let rn_root = resolve_node_package_root(
        toolchain.node_bin,
        &options.project_dir,
        "react-native/package.json",
    )?;
    let rn_version = read_pkg_version(&rn_root)?;
    let rn_minor = rn_version.split('.').nth(1).unwrap_or("0").to_owned();
    let hermes_version = resolve_hermes_version(&rn_root)?;

    let t_codegen = Instant::now();
    let (rn_manifest, codegen_dir) =
        prepare_bare_rn_codegen(options, build_root, toolchain.node_bin, &rn_root)?;
    reset_generated(build_root, "main.jsbundle")?;
    reset_generated(build_root, "main.jsbundle.map")?;
    reset_generated(build_root, "bundle-assets")?;

    let embed_js = should_embed_js_bundle(options, target);
    let js_bundle = build_root.path().join("main.jsbundle");
    let assets_dir = build_root.path().join("bundle-assets");
    if embed_js {
        let node = toolchain.node_bin;
        export_and_compile(options, node, &rn_root, &js_bundle, &assets_dir, |output| {
            bundle_bare_rn_js(node, options, output)
        })?;
    }
    timings.codegen = t_codegen.elapsed();

    let t_artifacts = Instant::now();
    let core_fw = fetch_bare_rn_frameworks(
        &rn_version,
        &hermes_version,
        cache_dir,
        frameworks_dir,
        options.configuration,
        options.output_format,
        env,
    )?;
    let header_bridge =
        prepare_react_header_bridge_with_rn_root(build_root, &core_fw.react, Some(&rn_root))?;
    timings.artifacts = t_artifacts.elapsed();

    let report = assemble_and_build_bare_rn(
        options,
        build_root,
        frameworks_dir,
        &codegen_dir,
        &rn_manifest,
        &core_fw,
        &header_bridge,
        &js_bundle,
        &assets_dir,
        embed_js,
        target,
        sim_install,
        slot,
        toolchain,
        installer,
        &rn_minor,
        packager_host,
        should_install,
        before_launch,
        env,
        timings,
    )?;
    timings.emit_if_human(options.output_format);
    Ok(report)
}

#[expect(
    clippy::too_many_arguments,
    reason = "assembles bare RN SwiftPM package, runs xtool build, and verifies Mach-O gates"
)]
fn assemble_and_build_bare_rn(
    options: &RunIosOptions,
    build_root: &SafeOutputRoot,
    frameworks_dir: &Path,
    codegen_dir: &Path,
    rn_manifest: &RnAutolinkingManifest,
    core_fw: &CoreFrameworkPaths,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    js_bundle: &Path,
    assets_dir: &Path,
    embed_js: bool,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    slot: BuildCacheSlot<'_>,
    toolchain: &BareRnToolchain<'_>,
    installer: XtoolInstallContext<'_>,
    rn_minor: &str,
    packager_host: Option<&str>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
    env: &EnvSnapshot,
    timings: &mut BuildPhaseTimings,
) -> Result<BareRnBuildReport, XdevError> {
    let t_stage = Instant::now();
    let app_root = build_root.open_subdir(&configured_subdir(
        target.app_subdir(),
        options.configuration,
    ))?;
    let project_ios = options.project_dir.join("ios");
    let discovered = discover_bare_rn_target(
        &project_ios,
        options.scheme.as_deref(),
        options.configuration,
    )?;
    let app_name = discovered.app_name.clone();
    let bundle_id = discovered.bundle_id.clone();

    let react_header_subdirs = collect_header_dirs(&header_bridge.react_headers_dir)?;
    let (installed_rn_packages, installed_pod_names) =
        collect_installed_package_and_pod_names(rn_manifest);
    let ctx = BuildContext {
        project_dir: &options.project_dir,
        app_root: &app_root,
        frameworks_root: frameworks_dir,
        codegen_ios_dir: &codegen_dir.join("build/generated/ios"),
        header_bridge,
        react_header_subdirs: &react_header_subdirs,
        core_frameworks: core_fw,
        swift_cpp_include: toolchain.swift_cpp_inc,
        macro_plugin_flags: &[],
        rn_minor,
        configuration: options.configuration,
        project_ios_dir: Some(&project_ios),
        ruby_bin: toolchain.ruby_bin,
        platform_dir_suffix: target.platform_dir_suffix(),
        installed_rn_packages: &installed_rn_packages,
        installed_pod_names: &installed_pod_names,
        pod_target_aliases: &BTreeMap::new(),
        darwin_sdk_version: toolchain.darwin_sdk_version,
    };

    let staged = stage_bare_rn_package(
        &ctx,
        rn_manifest,
        &discovered,
        target,
        js_bundle,
        assets_dir,
        embed_js,
        options.port,
        packager_host,
        env,
    )?;
    let guard_swift_path = staged
        .swift_objc_guard_dir
        .as_deref()
        .map(|guard_dir| build_bare_rn_swift_path(build_root, toolchain, Some(guard_dir)))
        .transpose()?;
    let effective_swift_path = guard_swift_path.as_deref().unwrap_or(installer.swift_path);
    timings.package = timings.package.saturating_add(t_stage.elapsed());

    compile_verify_and_install_bare_rn(
        options,
        build_root,
        &app_root,
        &app_name,
        &bundle_id,
        target,
        sim_install,
        slot,
        staged.nitro_modules,
        installer.with_swift_path(effective_swift_path),
        should_install,
        before_launch,
        timings,
    )
}

fn collect_installed_package_and_pod_names(
    rn_manifest: &RnAutolinkingManifest,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let installed_rn_packages = rn_manifest.dependencies.keys().cloned().collect();
    let installed_pod_names = rn_manifest
        .dependencies
        .values()
        .filter_map(|dep| dep.platforms.ios.as_ref())
        .filter_map(|ios| ios.podspec_path.file_stem())
        .filter_map(|stem| stem.to_str())
        .map(str::to_owned)
        .collect();
    (installed_rn_packages, installed_pod_names)
}

#[expect(
    clippy::too_many_arguments,
    reason = "stages bare RN targets, interop bridges, resources, and Package.swift"
)]
fn stage_bare_rn_package(
    ctx: &BuildContext<'_>,
    rn_manifest: &RnAutolinkingManifest,
    discovered: &DiscoveredIosTarget,
    target: LinuxBuildTarget,
    js_bundle: &Path,
    assets_dir: &Path,
    embed_js: bool,
    metro_port: u16,
    packager_host: Option<&str>,
    env: &EnvSnapshot,
) -> Result<StagedBareRnPackage, XdevError> {
    let staged_spm = if let Some((rn_headers, rn_deps_headers, spm_pkgs)) =
        discover_rn_swiftpm_packages(rn_manifest, ctx.core_frameworks)?
    {
        Some(stage_rn_swiftpm_workspace(
            ctx.app_root,
            ctx.codegen_ios_dir,
            ctx.core_frameworks,
            &rn_headers,
            &rn_deps_headers,
            &spm_pkgs,
        )?)
    } else {
        None
    };

    let skip_packages = staged_spm
        .as_ref()
        .map_or_else(BTreeSet::new, |spm| spm.handled_npm_packages.clone());
    let mut merged = merge_bare_rn_targets(ctx, rn_manifest, staged_spm.is_some(), &skip_packages)?;
    let mut nitro_modules = stage_nitro_interop_bridges(
        ctx.app_root,
        rn_manifest,
        target.platform_dir_suffix(),
        &skip_packages,
    )?;
    for name in staged_spm.iter().flat_map(|spm| &spm.nitro_modules) {
        if !nitro_modules.contains(name) {
            nitro_modules.push(name.clone());
        }
    }

    stage_bare_app_sources(ctx, discovered, &mut merged, target, embed_js, metro_port)?;
    let mut resources = stage_bare_rn_resources(
        ctx.app_root,
        discovered,
        js_bundle,
        assets_dir,
        embed_js,
        metro_port,
        packager_host,
        ctx.darwin_sdk_version,
        target.is_simulator(),
        env,
    )?;
    append_staged_pod_resource_bundles(ctx.app_root, &mut resources, &merged.pod_resource_bundles)?;
    write_bare_rn_manifests(
        ctx.app_root,
        &discovered.app_name,
        &discovered.bundle_id,
        &discovered.deployment_target,
        target,
        ctx.core_frameworks,
        ctx.header_bridge,
        &merged,
        staged_spm.as_ref(),
        &resources,
    )?;
    Ok(StagedBareRnPackage {
        nitro_modules,
        swift_objc_guard_dir: staged_spm.and_then(|spm| spm.swift_objc_guard_dir),
    })
}

fn stage_bare_app_sources(
    ctx: &BuildContext<'_>,
    discovered: &DiscoveredIosTarget,
    merged: &mut GeneratedTargetSet,
    target: LinuxBuildTarget,
    embed_js: bool,
    metro_port: u16,
) -> Result<(), XdevError> {
    let project_ios = ctx.project_dir.join("ios");
    copy_app_sources_and_objc_helper(
        ctx,
        &project_ios,
        &discovered.app_ios_src,
        &discovered.app_name,
        merged,
    )?;
    merged
        .app_swift_flags
        .extend(release_swift_flags(ctx.configuration));
    crate::metro_startup::stage(ctx.app_root, merged, target, embed_js, metro_port, None)
}

fn merge_bare_rn_targets(
    ctx: &BuildContext<'_>,
    rn_manifest: &RnAutolinkingManifest,
    use_rn_swiftpm_codegen: bool,
    skip_packages: &BTreeSet<String>,
) -> Result<GeneratedTargetSet, XdevError> {
    let mut merged = if use_rn_swiftpm_codegen {
        GeneratedTargetSet::default()
    } else {
        prepare_codegen_targets(ctx)?
    };
    let rn_targets = prepare_rn_library_targets(ctx, rn_manifest, None, skip_packages)?;
    merged.targets.extend(rn_targets.targets);
    merged.app_dependencies.extend(rn_targets.app_dependencies);
    merged.binary_targets.extend(rn_targets.binary_targets);
    merged.remote_packages.extend(rn_targets.remote_packages);
    merged.app_swift_flags.extend(rn_targets.app_swift_flags);
    merged.app_linker_flags.extend(rn_targets.app_linker_flags);
    merged.pending_packages.extend(rn_targets.pending_packages);
    merged
        .pod_resource_bundles
        .extend(rn_targets.pod_resource_bundles);
    merged
        .swift_bridge_flags
        .extend(rn_targets.swift_bridge_flags);
    merged
        .swift_target_deps
        .extend(rn_targets.swift_target_deps);
    propagate_swift_bridge_flags(&mut merged);
    Ok(merged)
}

fn finalize_and_verify_bare_rn_app(
    app_root: &SafeOutputRoot,
    built_app_path: &Path,
    app_name: &str,
    target: LinuxBuildTarget,
    embed_js: bool,
) -> Result<(RpathAuditReport, Option<FabricAuditReport>), XdevError> {
    if target.is_simulator() {
        prepare_simulator_app_bundle(built_app_path, app_name, target, !embed_js)?;
    } else {
        finalize_app_bundle_info_plist(built_app_path)?;
    }
    verify_bare_rn_gates(app_root, built_app_path, app_name, target)
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs xtool build, simulator signing, Mach-O gates, and simctl/USB install"
)]
fn compile_verify_and_install_bare_rn(
    options: &RunIosOptions,
    build_root: &SafeOutputRoot,
    app_root: &SafeOutputRoot,
    app_name: &str,
    bundle_id: &str,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    slot: BuildCacheSlot<'_>,
    nitro_modules: Vec<String>,
    installer: XtoolInstallContext<'_>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
    timings: &mut BuildPhaseTimings,
) -> Result<BareRnBuildReport, XdevError> {
    let triple_opt = target.is_simulator().then(|| target.triple());
    emit_build_phase(
        options.output_format,
        &format!(
            "[3/4] Compiling native React Native app via xtool ({})...",
            target.triple()
        ),
    );
    reset_generated(app_root, "xtool")?;
    let t_swift = Instant::now();
    run_xtool_build_for_triple_with_output(
        installer.xtool_bin,
        app_root.path(),
        installer.swift_path,
        options.configuration,
        triple_opt,
        options.output_format,
    )?;
    timings.swift = t_swift.elapsed();
    let t_pkg = Instant::now();
    let built_app_path = app_root
        .path()
        .join("xtool")
        .join(format!("{app_name}.app"));
    emit_build_phase(
        options.output_format,
        &format!("[4/4] Verifying Mach-O gates and preparing {app_name}..."),
    );
    let embed_js = should_embed_js_bundle(options, target);
    let (rpath_audit, fabric_audit) =
        finalize_and_verify_bare_rn_app(app_root, &built_app_path, app_name, target, embed_js)?;
    let app_bundle_path = cache_app_path(build_root.path(), slot.fingerprint, app_name)?;
    copy_app_bundle_to(&built_app_path, &app_bundle_path)?;
    let fingerprint = slot.fingerprint;
    slot.record(app_name, bundle_id, &app_bundle_path, target)?;
    let sim_out = install_bare_rn_artifact(
        target,
        sim_install,
        should_install,
        &installer.with_cached_build(fingerprint, options),
        &app_bundle_path,
        bundle_id,
        options,
        before_launch,
    )?;
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&app_bundle_path, out_path)?;
    }
    timings.package = timings.package.saturating_add(t_pkg.elapsed());
    let metro = inspect_metro_readiness(options, embed_js, should_install);

    Ok(BareRnBuildReport {
        app_name: app_name.to_owned(),
        bundle_identifier: bundle_id.to_owned(),
        app_bundle_path,
        fingerprint: fingerprint.to_owned(),
        cache_hit: false,
        nitro_modules,
        rpath_audit,
        fabric_audit,
        target_triple: target.triple().to_owned(),
        simulator: target.is_simulator(),
        simulator_udid: sim_out.udid,
        simulator_name: sim_out.name,
        simulator_pid: sim_out.pid,
        installed: should_install,
        metro,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "routes fresh bare RN install across simctl and USB xtool"
)]
fn install_bare_rn_artifact(
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    should_install: bool,
    installer: &XtoolInstallContext<'_>,
    artifact_path: &Path,
    bundle_id: &str,
    options: &RunIosOptions,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<SimLaunchOutcome, XdevError> {
    if !should_install {
        return Ok(SimLaunchOutcome::default());
    }
    if target.is_simulator() {
        return install_and_launch_on_simulator(
            sim_install,
            artifact_path,
            bundle_id,
            &[],
            before_launch,
        );
    }
    install_and_launch_app_in_context(
        installer,
        artifact_path,
        bundle_id,
        &options.device,
        &[],
        before_launch,
    )?;
    Ok(SimLaunchOutcome::default())
}

fn stage_nitro_interop_bridges(
    app_root: &SafeOutputRoot,
    rn_manifest: &RnAutolinkingManifest,
    platform_dir_suffix: &str,
    skip_packages: &BTreeSet<String>,
) -> Result<Vec<String>, XdevError> {
    let mut staged = Vec::new();
    for (pkg_name, dep) in &rn_manifest.dependencies {
        if skip_packages.contains(pkg_name) {
            continue;
        }
        if has_nitrogen_generated_ios(&dep.root) {
            let pod_stem = dep
                .platforms
                .ios
                .as_ref()
                .and_then(|ios| ios.podspec_path.file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or(pkg_name);
            let plan =
                prepare_nitro_module_interop_for_platform(app_root, pod_stem, platform_dir_suffix)?;
            staged.push(plan.module_name);
        }
    }
    Ok(staged)
}

fn require_bare_rn_tools(
    probe: &ToolchainProbe,
) -> Result<(&Path, &Path, &Path, PathBuf), XdevError> {
    let swift_bin = probe
        .swift_bin
        .as_deref()
        .ok_or_else(|| XdevError::new(ErrorCode::ProjectNotFound, "Swift toolchain not found"))?;
    let swift_inc = probe.swift_cpp_include.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "Swift C++ bridging header (include/swift/bridging) not found",
        )
    })?;
    let xtool_bin = probe
        .xtool_bin
        .as_deref()
        .ok_or_else(|| XdevError::new(ErrorCode::ProjectNotFound, "xtool not found on PATH"))?;
    let js_rt = resolve_js_runtime(ProjectKind::BareReactNative, probe)?;
    let node_bin = probe.node_bin.clone().unwrap_or(js_rt.binary);
    Ok((swift_bin, swift_inc, xtool_bin, node_bin))
}

fn compute_bare_rn_fingerprint(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    target: LinuxBuildTarget,
    packager_host: Option<String>,
    xtool_version: Option<&str>,
) -> Result<String, XdevError> {
    let ctx = FingerprintContext {
        kind: ProjectKind::BareReactNative,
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
        excluded_modules: Vec::new(),
        extra_native_dirs: Vec::new(),
    };
    Ok(compute_native_fingerprint(&options.project_dir, &ctx)?.sha256)
}

fn reuse_cached_bare_rn_build(
    options: &RunIosOptions,
    hit: &CachedBuildEntry,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    installer: XtoolInstallContext<'_>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<BareRnBuildReport, XdevError> {
    let short_fp = hit.fingerprint.get(..8).unwrap_or(&hit.fingerprint);
    emit_build_phase(
        options.output_format,
        &format!(
            "Reusing cached React Native build {} ({short_fp})",
            hit.app_name
        ),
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
    let sim_out = if should_install {
        if target.is_simulator() {
            install_and_launch_on_simulator(
                sim_install,
                &hit.app_bundle_path,
                &hit.bundle_identifier,
                &[],
                before_launch,
            )?
        } else {
            install_and_launch_app_in_context(
                &installer.with_cached_build(&hit.fingerprint, options),
                &hit.app_bundle_path,
                &hit.bundle_identifier,
                &options.device,
                &[],
                before_launch,
            )?;
            SimLaunchOutcome::default()
        }
    } else {
        SimLaunchOutcome::default()
    };
    let metro = inspect_metro_readiness(
        options,
        should_embed_js_bundle(options, target),
        should_install,
    );
    Ok(BareRnBuildReport {
        app_name: hit.app_name.clone(),
        bundle_identifier: hit.bundle_identifier.clone(),
        app_bundle_path: hit.app_bundle_path.clone(),
        fingerprint: hit.fingerprint.clone(),
        cache_hit: true,
        nitro_modules: Vec::new(),
        rpath_audit,
        fabric_audit: None,
        target_triple: target.triple().to_owned(),
        simulator: target.is_simulator(),
        simulator_udid: sim_out.udid,
        simulator_name: sim_out.name,
        simulator_pid: sim_out.pid,
        installed: should_install,
        metro,
    })
}

fn read_pkg_version(pkg_dir: &Path) -> Result<String, XdevError> {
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
                format!("missing version in {}", path.display()),
            )
        })
}

fn run_rn_cli_config(
    node_bin: &Path,
    project_dir: &Path,
) -> Result<(RnAutolinkingManifest, Vec<u8>), XdevError> {
    let local_bin = project_dir.join("node_modules/.bin/react-native");
    let stdout = if local_bin.is_file() {
        capture_checked_cmd(&local_bin, &["config"], project_dir)?
    } else {
        let cli_js = resolve_node_package_root(node_bin, project_dir, "react-native/package.json")?
            .join("cli.js");
        capture_checked_cmd(
            node_bin,
            &[&cli_js.to_string_lossy(), "config"],
            project_dir,
        )?
    };
    let parsed = parse_rn_autolinking(&stdout)?;
    Ok((parsed, stdout))
}

fn run_bare_rn_codegen(
    node_bin: &Path,
    project_dir: &Path,
    rn_root: &Path,
    codegen_dir: &Path,
    rn_raw: &[u8],
) -> Result<(), XdevError> {
    let al_dir = codegen_dir.join("build/generated/autolinking");
    fs::create_dir_all(&al_dir).map_err(|err| XdevError::io(&al_dir, &err))?;
    fs::write(al_dir.join("autolinking.json"), rn_raw)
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

fn bundle_bare_rn_js(
    node_bin: &Path,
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
    let entry = if project_dir.join("index.js").is_file() {
        "index.js"
    } else {
        "index.ts"
    };
    let bundle_s = output.bundle.to_string_lossy();
    let assets_s = output.assets_dir.to_string_lossy();
    let mut args = vec![
        "bundle",
        "--platform",
        "ios",
        "--dev",
        dev_flag,
        "--entry-file",
        entry,
        "--bundle-output",
        &bundle_s,
        "--assets-dest",
        &assets_s,
    ];
    let bytecode_args = output.bytecode_args();
    args.extend(bytecode_args.iter().map(String::as_str));
    let local_bin = project_dir.join("node_modules/.bin/react-native");
    if local_bin.is_file() {
        return run_checked_cmd(&local_bin, &args, project_dir, &[]);
    }
    let cli_js = resolve_node_package_root(node_bin, project_dir, "react-native/package.json")?
        .join("cli.js");
    let cli_js = cli_js.to_string_lossy();
    args.insert(0, &cli_js);
    run_checked_cmd(node_bin, &args, project_dir, &[])
}

fn fetch_bare_rn_frameworks(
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
    let specs = maven_artifact_urls_with_base(&base_url, rn_version, hermes_version, config);
    let policy = artifact_fetch_policy(env);
    let fetched = fetch_maven_artifact_set_with_progress(
        &specs,
        cache_dir,
        frameworks_dir,
        config,
        &policy,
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

fn discover_bare_rn_target(
    project_ios: &Path,
    requested_scheme: Option<&str>,
    configuration: BuildConfiguration,
) -> Result<DiscoveredIosTarget, XdevError> {
    discover_configured_target(project_ios, requested_scheme, None, "16.4", configuration)
}

fn copy_app_sources_and_objc_helper(
    ctx: &BuildContext<'_>,
    project_ios: &Path,
    app_ios_src: &Path,
    app_name: &str,
    merged: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let app_root = ctx.app_root;
    let swift_dir = app_root.path().join("Sources").join(app_name);
    let objc_name = format!("{app_name}_AppObjC");
    let objc_dir = app_root.path().join("Sources").join(&objc_name);
    let objc_inc = objc_dir.join("include");
    let mut swift_count = 0usize;
    let mut objc_count = 0usize;

    let entries = fs::read_dir(app_ios_src).map_err(|err| XdevError::io(app_ios_src, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(app_ios_src, &err))?;
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("swift") => {
                swift_count += 1;
                let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                app_root
                    .write_regenerable_if_changed(&swift_dir.join(entry.file_name()), &bytes)?;
            }
            Some("m" | "mm" | "c" | "cpp" | "cc") => {
                objc_count += 1;
                let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                app_root.write_regenerable_if_changed(
                    &objc_dir.join("native").join(entry.file_name()),
                    &bytes,
                )?;
            }
            Some("h" | "hpp") => {
                let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                app_root.write_regenerable_if_changed(&objc_inc.join(entry.file_name()), &bytes)?;
            }
            _ => {}
        }
    }
    swift_count = swift_count.saturating_add(copy_root_swift_if_needed(
        app_root,
        project_ios,
        app_ios_src,
        &swift_dir,
    )?);
    if objc_count > 0 {
        emit_app_objc_helper_target(ctx, &swift_dir, swift_count, &objc_name, &objc_inc, merged)?;
    }
    Ok(())
}

fn emit_app_objc_helper_target(
    ctx: &BuildContext<'_>,
    swift_dir: &Path,
    swift_count: usize,
    objc_name: &str,
    objc_inc: &Path,
    merged: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let (app_root, header_bridge) = (ctx.app_root, ctx.header_bridge);
    let mod_name = objc_name.replace('-', "_");
    app_root.write_regenerable_if_changed(
        &objc_inc.join("module.modulemap"),
        format!("module {mod_name} {{\n  umbrella \".\"\n  export *\n}}\n").as_bytes(),
    )?;
    let mut c_flags = vec![
        "-ivfsoverlay".to_owned(),
        header_bridge.vfs_yaml_path.to_string_lossy().into_owned(),
        format!("-I{}", header_bridge.react_headers_dir.display()),
        format!(
            "-I{}",
            ctx.core_frameworks
                .react_dependencies
                .join("Headers")
                .display()
        ),
        format!("-I{}", header_bridge.react_forwarding_dir.display()),
        format!("-I{}", objc_inc.display()),
        "-DRCT_NEW_ARCH_ENABLED=1".to_owned(),
    ];
    if ctx.configuration == BuildConfiguration::Release {
        c_flags.push(RELEASE_DEFINE.to_owned());
    }
    if header_bridge.layout == ReactHeaderLayout::SynthesizedVfs {
        c_flags.push("-Wno-non-modular-include-in-framework-module".to_owned());
    }
    let mut cxx_flags = c_flags.clone();
    cxx_flags.push("-std=c++20".to_owned());
    let deps_json = serde_json::to_string(&merged.app_dependencies).unwrap_or_default();
    let c_json = serde_json::to_string(&c_flags).unwrap_or_default();
    let cxx_json = serde_json::to_string(&cxx_flags).unwrap_or_default();
    merged.targets.push(format!(
        ".target(name: {objc_name:?}, dependencies: {deps_json}, sources: [\"native\"], publicHeadersPath: \"include\", cSettings: [.unsafeFlags({c_json})], cxxSettings: [.unsafeFlags({cxx_json})], linkerSettings: [.linkedFramework(\"Foundation\"), .linkedFramework(\"UIKit\"), .linkedLibrary(\"c++\"), .unsafeFlags([\"-Xlinker\", \"-ObjC\"])])"
    ));
    merged.app_dependencies.push(objc_name.to_owned());
    if swift_count == 0 {
        app_root.write_regenerable_if_changed(
            &swift_dir.join("EntryStub.swift"),
            format!("@_exported import {mod_name}\n").as_bytes(),
        )?;
    }
    Ok(())
}

fn parse_targeted_device_family(raw: Option<&str>) -> Vec<i64> {
    let mut out = Vec::new();
    if let Some(text) = raw {
        for part in text.split(',') {
            if let Ok(val) = part.trim().parse::<i64>()
                && !out.contains(&val)
            {
                out.push(val);
            }
        }
    }
    if out.is_empty() { vec![1] } else { out }
}

fn build_bare_rn_plist_vars(
    discovered: &DiscoveredIosTarget,
    metro_port: u16,
) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for (key, raw_val) in &discovered.build_settings {
        let expanded = raw_val
            .replace("$(TARGET_NAME)", &discovered.app_name)
            .replace("$(PRODUCT_NAME)", &discovered.app_name);
        if !expanded.contains("$(") {
            vars.insert(key.clone(), expanded);
        }
    }
    vars.insert("TARGET_NAME".to_owned(), discovered.app_name.clone());
    vars.insert("DEVELOPMENT_LANGUAGE".to_owned(), "en".to_owned());
    vars.insert("EXECUTABLE_NAME".to_owned(), discovered.app_name.clone());
    vars.insert(
        "PRODUCT_MODULE_NAME".to_owned(),
        discovered.app_name.clone(),
    );
    vars.insert(
        "PRODUCT_BUNDLE_IDENTIFIER".to_owned(),
        discovered.bundle_id.clone(),
    );
    vars.insert("PRODUCT_NAME".to_owned(), discovered.app_name.clone());
    vars.insert("PRODUCT_BUNDLE_PACKAGE_TYPE".to_owned(), "APPL".to_owned());
    vars.insert("RCT_METRO_PORT".to_owned(), metro_port.to_string());
    vars
}

#[expect(
    clippy::too_many_arguments,
    reason = "stages bare RN Info.plist, storyboards, asset catalogs, privacy, and JS resources"
)]
fn stage_bare_rn_resources(
    app_root: &SafeOutputRoot,
    discovered: &DiscoveredIosTarget,
    js_bundle: &Path,
    assets_dir: &Path,
    embed_js: bool,
    metro_port: u16,
    packager_host: Option<&str>,
    darwin_sdk_version: Option<&str>,
    is_simulator: bool,
    env: &EnvSnapshot,
) -> Result<Vec<String>, XdevError> {
    let raw_plist = fs::read(discovered.app_ios_src.join("Info.plist"))
        .map_err(|err| XdevError::io(&discovered.app_ios_src.join("Info.plist"), &err))?;
    let device_family = parse_targeted_device_family(discovered.targeted_device_family.as_deref());
    let vars = build_bare_rn_plist_vars(discovered, metro_port);

    reset_generated(app_root, "Resources")?;
    let res_dir = app_root
        .open_subdir(Path::new("Resources"))?
        .path()
        .to_path_buf();

    let compiled_stems = stage_launch_storyboards(app_root, &discovered.app_ios_src)?;
    let requested_storyboard = extract_launch_storyboard_name(&raw_plist);
    let matched_storyboard = requested_storyboard
        .as_deref()
        .and_then(|name| compiled_stems.iter().find(|stem| stem.as_str() == name))
        .map(String::as_str);
    let mut prepared = prepare_ios_info_plist_with_launch_storyboard(
        &raw_plist,
        &vars,
        &device_family,
        matched_storyboard,
    )?;
    stage_asset_catalogs(
        app_root,
        &res_dir,
        &discovered.app_ios_src,
        is_simulator,
        &device_family,
        &mut prepared,
        env,
    )?;
    if let Some(sdk_ver) = darwin_sdk_version {
        prepared = stamp_ios_sdk_info_plist(&prepared, sdk_ver, is_simulator)?;
    }
    app_root.write_if_changed(&app_root.path().join("Info.plist"), &prepared)?;

    stage_bare_rn_bundle_files(
        app_root,
        &discovered.app_ios_src,
        &res_dir,
        js_bundle,
        assets_dir,
        embed_js,
        packager_host,
    )?;
    list_staged_resource_entries(&res_dir)
}

fn stage_bare_rn_bundle_files(
    app_root: &SafeOutputRoot,
    app_ios_src: &Path,
    res_dir: &Path,
    js_bundle: &Path,
    assets_dir: &Path,
    embed_js: bool,
    packager_host: Option<&str>,
) -> Result<(), XdevError> {
    let privacy = app_ios_src.join("PrivacyInfo.xcprivacy");
    if privacy
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
    {
        let bytes = fs::read(&privacy).map_err(|err| XdevError::io(&privacy, &err))?;
        app_root.write_regenerable_if_changed(&res_dir.join("PrivacyInfo.xcprivacy"), &bytes)?;
    }
    if embed_js {
        require_bundle(js_bundle)?;
        let bytes = fs::read(js_bundle).map_err(|err| XdevError::io(js_bundle, &err))?;
        app_root.write_regenerable_if_changed(&res_dir.join("main.jsbundle"), &bytes)?;
        let nested_assets = assets_dir.join("assets");
        if nested_assets.is_dir() {
            let mut unused = Vec::new();
            copy_bare_assets_tree(
                app_root,
                &nested_assets,
                &res_dir.join("assets"),
                &mut unused,
            )?;
        }
    }
    if let Some(host) = packager_host {
        app_root.write_regenerable_if_changed(
            &res_dir.join("ip.txt"),
            format!("{host}\n").as_bytes(),
        )?;
    }
    Ok(())
}

fn copy_bare_assets_tree(
    app_root: &SafeOutputRoot,
    src_root: &Path,
    dst_root: &Path,
    staged: &mut Vec<String>,
) -> Result<(), XdevError> {
    let mut stack = vec![src_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry_res in entries {
            let entry = entry_res.map_err(|err| XdevError::io(&dir, &err))?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let rel = path.strip_prefix(src_root).unwrap_or(&path);
            let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
            app_root.write_regenerable_if_changed(&dst_root.join(rel), &bytes)?;
            staged.push(format!(
                "Resources/assets/{}",
                rel.to_string_lossy().replace('\\', "/")
            ));
        }
    }
    Ok(())
}

fn collect_bare_rn_binaries_and_deps(
    app_root: &SafeOutputRoot,
    core_fw: &CoreFrameworkPaths,
    merged: &GeneratedTargetSet,
    staged_spm: Option<&StagedRnSwiftpm>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut binaries = BTreeMap::new();
    if staged_spm.is_none() {
        for (name, path) in [
            ("React", &core_fw.react),
            ("ReactNativeDependencies", &core_fw.react_dependencies),
            (core_fw.hermes_target_name(), &core_fw.hermes),
        ] {
            binaries.insert(
                name.to_owned(),
                relative_path(app_root.path(), path)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    for (name, path) in &merged.binary_targets {
        binaries.insert(
            name.clone(),
            relative_path(app_root.path(), path)
                .to_string_lossy()
                .into_owned(),
        );
    }

    let mut deps = staged_spm.map_or_else(Vec::new, |spm| spm.app_product_deps.clone());
    for name in binaries.keys() {
        if !deps.contains(name) {
            deps.push(name.clone());
        }
    }
    for dep in &merged.app_dependencies {
        if !deps.contains(dep) {
            deps.push(dep.clone());
        }
    }
    (binaries, deps)
}

fn collect_bare_rn_flags(
    target: LinuxBuildTarget,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    merged: &GeneratedTargetSet,
    has_staged_spm: bool,
) -> (Vec<String>, Vec<String>) {
    let mut swift_flags = if has_staged_spm {
        Vec::new()
    } else {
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
        flags
    };
    swift_flags.extend(merged.app_swift_flags.clone());

    let mut linker_flags = Vec::new();
    if target.is_simulator() {
        linker_flags.push("-Xlinker".to_owned());
        linker_flags.push("-adhoc_codesign".to_owned());
    }
    linker_flags.push("-Xlinker".to_owned());
    linker_flags.push("-ObjC".to_owned());
    linker_flags.extend(merged.app_linker_flags.clone());
    (swift_flags, linker_flags)
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders bare RN Package.swift and xtool.yml under 70 lines"
)]
fn write_bare_rn_manifests(
    app_root: &SafeOutputRoot,
    app_name: &str,
    bundle_id: &str,
    deployment_target: &str,
    target: LinuxBuildTarget,
    core_fw: &CoreFrameworkPaths,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    merged: &GeneratedTargetSet,
    staged_spm: Option<&StagedRnSwiftpm>,
    resources: &[String],
) -> Result<(), XdevError> {
    let (binaries, deps) = collect_bare_rn_binaries_and_deps(app_root, core_fw, merged, staged_spm);
    let (swift_flags, linker_flags) =
        collect_bare_rn_flags(target, header_bridge, merged, staged_spm.is_some());

    let mut remote_pkgs = staged_spm.map_or_default(|spm| spm.package_clauses.clone());
    remote_pkgs.extend(deduplicate_remote_package_clauses(&merged.remote_packages));
    let pkg = render_app_package_swift_with_linker_flags(
        app_name,
        deployment_target,
        &remote_pkgs,
        &binaries,
        &merged.targets,
        &deps,
        &swift_flags,
        &linker_flags,
    );
    write_app_package_swift_and_invalidate_resolved(app_root, &pkg)?;
    let yml = render_xtool_yml(bundle_id, Some("Info.plist"), None, resources);
    app_root.write_if_changed(&app_root.path().join("xtool.yml"), yml.as_bytes())?;
    Ok(())
}

fn verify_bare_rn_gates(
    app_root: &SafeOutputRoot,
    app_bundle_path: &Path,
    app_name: &str,
    target: LinuxBuildTarget,
) -> Result<(RpathAuditReport, Option<FabricAuditReport>), XdevError> {
    let rpath = verify_rpath_for_target(app_bundle_path, app_name, target)?;
    let spm_provider = app_root
        .path()
        .join("build/generated/ios/ReactCodegen/RCTThirdPartyComponentsProvider.mm");
    let legacy_provider = app_root
        .path()
        .join("Sources/ReactCodegen/RCTThirdPartyComponentsProvider.mm");
    let provider = if spm_provider.is_file() {
        spm_provider
    } else {
        legacy_provider
    };
    let fabric = if provider.is_file() {
        let src = fs::read_to_string(&provider).map_err(|err| XdevError::io(&provider, &err))?;
        let report = verify_fabric_components(&app_bundle_path.join(app_name), &src)?;
        if !report.missing_classes.is_empty() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "bare RN Fabric Gate failed: missing classes: {}",
                    report.missing_classes.join(", ")
                ),
            ));
        }
        Some(report)
    } else {
        None
    };
    Ok((rpath, fabric))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn standalone_bare_rn_reuses_codegen_until_a_spec_changes() {
        use xdev_core::cli::{Command, parse_command};

        let dir = TempDir::new().unwrap();
        let project = dir.path().join("project");
        let rn = project.join("node_modules/react-native");
        fs::create_dir_all(&rn).unwrap();
        fs::write(rn.join("package.json"), "{}").unwrap();
        fs::create_dir_all(project.join("specs")).unwrap();
        let build = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let node = dir.path().join("node");
        fs::write(
            &node,
            r#"#!/bin/sh
case "$2" in
    config) echo '{"dependencies":{}}' ;;
    --path) mkdir -p "$7/build/generated/ios" ;;
    *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        crate::test_support::make_executable(&node).unwrap();
        let args = ["run:ios".to_owned(), "--no-bundler".to_owned()];
        let Command::RunIos(opts) = parse_command(&args, &project).unwrap() else {
            panic!("expected run:ios");
        };

        let cold = prepare_bare_rn_codegen(&opts, &build, &node, &rn).unwrap();
        fs::remove_file(&node).unwrap();
        assert_eq!(
            prepare_bare_rn_codegen(&opts, &build, &node, &rn).unwrap(),
            cold
        );
        fs::write(
            project.join("specs/NativeDemo.ts"),
            "export interface Spec {}",
        )
        .unwrap();
        assert!(prepare_bare_rn_codegen(&opts, &build, &node, &rn).is_err());
    }

    #[test]
    fn generates_objc_guarded_nitro_swift_interop_header_and_classifies_registration_files() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let plan = prepare_nitro_module_interop(&root, "NitroMmkv").unwrap();
        assert_eq!(plan.cxx_target, "NitroMmkv_Cxx");
        assert_eq!(plan.swift_target, "NitroMmkv");
        assert_eq!(plan.registration_target, "NitroMmkvRegistration");

        let header =
            fs::read_to_string(dir.path().join("Headers/SwiftInterop/NitroMmkv-Swift.h")).unwrap();
        assert!(header.contains("#pragma push_macro(\"__OBJC__\")"));
        assert!(header.contains("#undef __OBJC__"));
        assert!(header.contains("#pragma pop_macro(\"__OBJC__\")"));

        assert!(is_nitrogen_registration_source(
            "nitrogen/generated/ios/NitroMmkv-Swift-Cxx-Bridge.cpp"
        ));
        assert!(is_nitrogen_registration_source(
            "nitrogen/generated/ios/c++/HybridMMKVSpecSwift.cpp"
        ));
        assert!(is_nitrogen_registration_source(
            "ios/NitroMmkvAutolinking.mm"
        ));
        assert!(!is_nitrogen_registration_source("cpp/HybridMMKV.cpp"));
    }

    #[test]
    fn simulator_nitro_interop_targets_iphonesimulator_modulemap_dir() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let plan = prepare_nitro_module_interop_for_platform(&root, "NitroMmkv", "iphonesimulator")
            .unwrap();
        assert_eq!(plan.swift_target, "NitroMmkv");
        let header =
            fs::read_to_string(dir.path().join("Headers/SwiftInterop/NitroMmkv-Swift.h")).unwrap();
        assert!(header.contains("GeneratedModuleMaps-iphonesimulator/NitroMmkv-Swift.h"));
    }

    fn write_bare_rn_ios_fixtures(src: &Path) {
        fs::create_dir_all(src).unwrap();
        fs::write(
            src.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>$(EXECUTABLE_NAME)</string>
  <key>CFBundleIdentifier</key><string>$(PRODUCT_BUNDLE_IDENTIFIER)</string>
  <key>CFBundleName</key><string>$(PRODUCT_NAME)</string>
  <key>CFBundleShortVersionString</key><string>$(MARKETING_VERSION)</string>
  <key>CFBundleVersion</key><string>$(CURRENT_PROJECT_VERSION)</string>
  <key>UILaunchStoryboardName</key><string>LaunchScreen</string>
  <key>UISceneDelegateClassName</key><string>$(PRODUCT_MODULE_NAME).SceneDelegate</string>
</dict></plist>"#,
        )
        .unwrap();
        fs::write(
            src.join("LaunchScreen.storyboard"),
            r#"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.Storyboard.XIB" version="3.0" toolsVersion="13122.16" targetRuntime="iOS.CocoaTouch" propertyAccessControl="none" useAutolayout="YES" launchScreen="YES" useTraitCollections="YES" initialViewController="01J-lp-oVM">
  <scenes><scene sceneID="EHf-IW-A2E"><objects>
    <viewController id="01J-lp-oVM" sceneMemberID="viewController"><view key="view" contentMode="scaleToFill" id="Ze5-6b-2t3"/></viewController>
    <placeholder placeholderIdentifier="IBFirstResponder" id="iYj-Kq-Ea1" userLabel="First Responder" sceneMemberID="firstResponder"/>
  </objects></scene></scenes>
</document>"#,
        )
        .unwrap();
        let icon_dir = src.join("Images.xcassets/AppIcon.appiconset");
        fs::create_dir_all(&icon_dir).unwrap();
        fs::write(
            src.join("Images.xcassets/Contents.json"),
            r#"{"info":{"version":1,"author":"xcode"}}"#,
        )
        .unwrap();
        fs::write(
            icon_dir.join("Contents.json"),
            r#"{"images":[{"size":"1024x1024","idiom":"universal","platform":"ios","filename":"1024.png"}],"info":{"version":1,"author":"xcode"}}"#,
        )
        .unwrap();
        let png = [
            0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
            0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 10, b'I', b'D',
            b'A', b'T', 0x78, 0x9c, 0x63, 0, 1, 0, 0, 5, 0, 1, 0x0d, 0x0a, 0x2d, 0xb4, 0, 0, 0, 0,
            b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];
        fs::write(icon_dir.join("1024.png"), png).unwrap();
        fs::write(src.join("PrivacyInfo.xcprivacy"), "<plist/>").unwrap();
    }

    #[test]
    fn stage_bare_rn_resources_expands_pbxproj_vars_and_compiles_resources() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("ios/DemoApp");
        write_bare_rn_ios_fixtures(&src);

        let js_bundle = dir.path().join("main.jsbundle");
        fs::write(&js_bundle, b"console.log('hi');").unwrap();
        let assets = dir.path().join("bundle-assets");
        fs::create_dir_all(&assets).unwrap();

        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let discovered = DiscoveredIosTarget {
            app_name: "DemoApp".to_owned(),
            app_ios_src: src,
            bundle_id: "com.example.demo".to_owned(),
            deployment_target: "16.0".to_owned(),
            build_settings: BTreeMap::from([
                ("CURRENT_PROJECT_VERSION".to_owned(), "42".to_owned()),
                ("MARKETING_VERSION".to_owned(), "2.5.0".to_owned()),
            ]),
            targeted_device_family: Some("1,2".to_owned()),
        };

        let staged = stage_bare_rn_resources(
            &app_root,
            &discovered,
            &js_bundle,
            &assets,
            true,
            8081,
            None,
            Some("27.0"),
            false,
            &EnvSnapshot::default(),
        )
        .unwrap();

        let plist_val =
            plist::from_file::<_, plist::Value>(app_root.path().join("Info.plist")).unwrap();
        let dict = plist_val.as_dictionary().unwrap();
        assert_eq!(
            dict.get("CFBundleVersion").and_then(|v| v.as_string()),
            Some("42")
        );
        assert_eq!(
            dict.get("CFBundleShortVersionString")
                .and_then(|v| v.as_string()),
            Some("2.5.0")
        );
        assert_eq!(
            dict.get("UISceneDelegateClassName")
                .and_then(|v| v.as_string()),
            Some("DemoApp.SceneDelegate")
        );
        assert_eq!(
            dict.get("UIDeviceFamily")
                .and_then(|v| v.as_array())
                .unwrap()
                .len(),
            2
        );

        assert!(staged.contains(&"Resources/Assets.car".to_owned()));
        assert!(staged.contains(&"Resources/LaunchScreen.storyboardc".to_owned()));
        assert!(staged.contains(&"Resources/PrivacyInfo.xcprivacy".to_owned()));
        assert!(staged.contains(&"Resources/main.jsbundle".to_owned()));
    }
}
