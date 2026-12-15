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

use xdev_core::autolinking::{RnAutolinkingManifest, parse_rn_autolinking};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, FingerprintContext, NativeBuildCache, compute_native_fingerprint,
};
use xdev_core::macho::{FabricAuditReport, RpathAuditReport, verify_fabric_components};
use xdev_core::model::{
    BuildConfiguration, BundlerPolicy, DeviceSelector, InstallPolicy, ProjectKind, RunIosOptions,
};
use xdev_core::overlay::{
    SafeOutputRoot, prepare_react_header_bridge, relative_path,
    render_app_package_swift_with_linker_flags, render_xtool_yml, write_swift_interop_headers,
};
use xdev_core::plist_util::{prepare_ios_info_plist, stamp_ios_sdk_info_plist};

use crate::artifacts::{
    fetch_maven_artifact_set, maven_artifact_urls_with_base, resolve_hermes_version,
    resolve_maven_base_url,
};
use crate::build_common::{
    BeforeLaunchHook, LinuxBuildTarget, SimInstallTarget, SimLaunchOutcome, artifact_fetch_policy,
    cache_app_path, cache_matches_live_metro_policy, cache_matches_sdk_version,
    cache_matches_target, can_reuse_native_build_cache, capture_checked_cmd, configured_subdir,
    copy_app_bundle_to, copy_root_swift_if_needed, discover_configured_target,
    finalize_app_bundle_info_plist, install_and_launch_app_with_hook,
    install_and_launch_on_simulator, lock_build, prepare_simulator_app_bundle, require_bundle,
    reset_generated, resolve_build_root, resolve_default_packager_host, resolve_linux_build_target,
    resolve_node_package_root, resolve_shared_cache_dir, resolve_shared_frameworks_dir,
    run_checked_cmd, run_xtool_build_for_triple, should_embed_js_bundle, verify_rpath_for_target,
    write_app_package_swift_and_invalidate_resolved,
};
use crate::darwin_tools::build_swift_tool_path;
use crate::expo_targets::{
    BuildContext, CoreFrameworkPaths, GeneratedTargetSet, append_staged_pod_resource_bundles,
    collect_header_dirs, deduplicate_remote_package_clauses, prepare_codegen_targets,
    prepare_rn_library_targets, propagate_swift_bridge_flags,
};
use crate::toolchain::{EnvSnapshot, ToolchainProbe, resolve_js_runtime};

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
    let (build_root, cache_dir, frameworks_dir, fp_cache_path) =
        open_bare_rn_build_dirs(&options.project_dir, env)?;
    let should_install = options.install == InstallPolicy::Install
        && options.device != DeviceSelector::GenericBuildOnly;
    let (target, sim_install) = resolve_linux_build_target(options, should_install, env)?;
    let packager_host = resolve_default_packager_host(options.configuration, options.bundler, env);
    let fingerprint = compute_bare_rn_fingerprint(
        &options.project_dir,
        options,
        probe,
        target,
        packager_host.clone(),
    )?;
    let _lock = lock_build(&build_root)?;
    let mut fp_cache = NativeBuildCache::load_or_empty(&fp_cache_path)?;
    let sdk_root = probe.darwin_sdk.as_ref().map(|s| s.bundle_root.as_path());
    let sdk_ver = probe.darwin_sdk.as_ref().map(|s| s.sdk_version.as_str());
    let swift_path = build_swift_tool_path(
        &build_root,
        swift_bin,
        &env.path,
        env.xdev_exe.as_deref(),
        sdk_root,
    )?;
    let need_signed_cache = should_install && !target.is_simulator();

    if can_reuse_native_build_cache(options)
        && let Some(hit) = fp_cache.lookup_valid_for(&fingerprint, need_signed_cache)
        && bare_rn_cache_matches(hit, build_root.path(), options, target, sdk_ver)
    {
        return reuse_cached_bare_rn_build(
            options,
            hit,
            target,
            sim_install.as_ref(),
            xtool_bin,
            &swift_path,
            should_install,
            before_launch,
        );
    }

    build_and_record_bare_rn(
        options,
        env,
        &build_root,
        &cache_dir,
        &frameworks_dir,
        &fp_cache_path,
        &mut fp_cache,
        target,
        sim_install.as_ref(),
        &fingerprint,
        packager_host.as_deref(),
        swift_cpp_inc,
        xtool_bin,
        probe.ruby_bin.as_deref(),
        sdk_ver,
        &node_bin,
        &swift_path,
        should_install,
        before_launch,
    )
}

fn bare_rn_cache_matches(
    hit: &CachedBuildEntry,
    build_dir: &Path,
    options: &RunIosOptions,
    target: LinuxBuildTarget,
    expected_sdk_version: Option<&str>,
) -> bool {
    cache_matches_target(hit, build_dir, target)
        && cache_matches_live_metro_policy(
            &hit.app_bundle_path,
            should_embed_js_bundle(options, target),
            None,
        )
        && cache_matches_sdk_version(
            &hit.app_bundle_path,
            &hit.app_name,
            target,
            expected_sdk_version,
            true,
        )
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
    fp_cache_path: &Path,
    fp_cache: &mut NativeBuildCache,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    fingerprint: &str,
    packager_host: Option<&str>,
    swift_cpp_inc: &Path,
    xtool_bin: &Path,
    ruby_bin: Option<&Path>,
    darwin_sdk_version: Option<&str>,
    node_bin: &Path,
    swift_path: &str,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<BareRnBuildReport, XdevError> {
    let rn_root =
        resolve_node_package_root(node_bin, &options.project_dir, "react-native/package.json")?;
    let rn_version = read_pkg_version(&rn_root)?;
    let rn_minor = rn_version.split('.').nth(1).unwrap_or("0").to_owned();
    let hermes_version = resolve_hermes_version(&rn_root)?;

    let (rn_manifest, rn_raw) = run_rn_cli_config(node_bin, &options.project_dir)?;
    reset_generated(build_root, "codegen")?;
    reset_generated(build_root, "main.jsbundle")?;
    reset_generated(build_root, "bundle-assets")?;
    let codegen_dir = build_root.path().join("codegen");
    run_bare_rn_codegen(
        node_bin,
        &options.project_dir,
        &rn_root,
        &codegen_dir,
        &rn_raw,
    )?;

    let embed_js = should_embed_js_bundle(options, target);
    let js_bundle = build_root.path().join("main.jsbundle");
    let assets_dir = build_root.path().join("bundle-assets");
    if embed_js {
        bundle_bare_rn_js(
            node_bin,
            &options.project_dir,
            options,
            &js_bundle,
            &assets_dir,
        )?;
    }

    let core_fw = fetch_bare_rn_frameworks(
        &rn_version,
        &hermes_version,
        cache_dir,
        frameworks_dir,
        options.configuration,
        env,
    )?;
    let header_bridge = prepare_react_header_bridge(build_root, &core_fw.react)?;

    let mut report = assemble_and_build_bare_rn(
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
        fingerprint,
        swift_cpp_inc,
        ruby_bin,
        darwin_sdk_version,
        xtool_bin,
        swift_path,
        &rn_minor,
        packager_host,
        should_install,
        before_launch,
    )?;
    fingerprint.clone_into(&mut report.fingerprint);
    record_bare_rn_cache(fp_cache, fp_cache_path, &report)?;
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
    fingerprint: &str,
    swift_cpp_inc: &Path,
    ruby_bin: Option<&Path>,
    darwin_sdk_version: Option<&str>,
    xtool_bin: &Path,
    swift_path: &str,
    rn_minor: &str,
    packager_host: Option<&str>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<BareRnBuildReport, XdevError> {
    let app_root = build_root.open_subdir(&configured_subdir(
        target.app_subdir(),
        options.configuration,
    ))?;
    let project_ios = options.project_dir.join("ios");
    let (app_name, app_ios_src, bundle_id, deployment_target) = discover_bare_rn_target(
        &project_ios,
        options.scheme.as_deref(),
        options.configuration,
    )?;

    let react_header_subdirs = collect_header_dirs(&header_bridge.react_headers_dir)?;
    let installed_rn_packages: BTreeSet<String> =
        rn_manifest.dependencies.keys().cloned().collect();
    let installed_pod_names: BTreeSet<String> = rn_manifest
        .dependencies
        .values()
        .filter_map(|dep| dep.platforms.ios.as_ref())
        .filter_map(|ios| ios.podspec_path.file_stem())
        .filter_map(|stem| stem.to_str())
        .map(str::to_owned)
        .collect();
    let ctx = BuildContext {
        project_dir: &options.project_dir,
        app_root: &app_root,
        frameworks_root: frameworks_dir,
        codegen_ios_dir: &codegen_dir.join("build/generated/ios"),
        header_bridge,
        react_header_subdirs: &react_header_subdirs,
        core_frameworks: core_fw,
        swift_cpp_include: swift_cpp_inc,
        macro_plugin_flags: &[],
        rn_minor,
        configuration: options.configuration,
        project_ios_dir: Some(&project_ios),
        ruby_bin,
        platform_dir_suffix: target.platform_dir_suffix(),
        installed_rn_packages: &installed_rn_packages,
        installed_pod_names: &installed_pod_names,
        pod_target_aliases: &BTreeMap::new(),
        darwin_sdk_version,
    };

    let nitro_modules = stage_bare_rn_package(
        &ctx,
        rn_manifest,
        &app_ios_src,
        &app_name,
        &bundle_id,
        &deployment_target,
        target,
        js_bundle,
        assets_dir,
        embed_js,
        options.port,
        packager_host,
    )?;

    compile_verify_and_install_bare_rn(
        options,
        build_root,
        &app_root,
        &app_name,
        &bundle_id,
        target,
        sim_install,
        fingerprint,
        nitro_modules,
        xtool_bin,
        swift_path,
        should_install,
        before_launch,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "stages bare RN targets, interop bridges, resources, and Package.swift"
)]
fn stage_bare_rn_package(
    ctx: &BuildContext<'_>,
    rn_manifest: &RnAutolinkingManifest,
    app_ios_src: &Path,
    app_name: &str,
    bundle_id: &str,
    deployment_target: &str,
    target: LinuxBuildTarget,
    js_bundle: &Path,
    assets_dir: &Path,
    embed_js: bool,
    metro_port: u16,
    packager_host: Option<&str>,
) -> Result<Vec<String>, XdevError> {
    let mut merged = merge_bare_rn_targets(ctx, rn_manifest)?;
    let nitro_modules =
        stage_nitro_interop_bridges(ctx.app_root, rn_manifest, target.platform_dir_suffix())?;
    let project_ios = ctx.project_dir.join("ios");
    copy_app_sources_and_objc_helper(
        ctx.app_root,
        &project_ios,
        app_ios_src,
        app_name,
        ctx.header_bridge,
        ctx.core_frameworks,
        &mut merged,
    )?;
    let mut resources = stage_bare_rn_resources(
        ctx.app_root,
        app_ios_src,
        app_name,
        bundle_id,
        js_bundle,
        assets_dir,
        embed_js,
        metro_port,
        packager_host,
        ctx.darwin_sdk_version,
        target.is_simulator(),
    )?;
    append_staged_pod_resource_bundles(ctx.app_root, &mut resources, &merged.pod_resource_bundles)?;
    write_bare_rn_manifests(
        ctx.app_root,
        app_name,
        bundle_id,
        deployment_target,
        target,
        ctx.core_frameworks,
        ctx.header_bridge,
        merged,
        &resources,
    )?;
    Ok(nitro_modules)
}

fn merge_bare_rn_targets(
    ctx: &BuildContext<'_>,
    rn_manifest: &RnAutolinkingManifest,
) -> Result<GeneratedTargetSet, XdevError> {
    let mut merged = prepare_codegen_targets(ctx)?;
    let rn_targets = prepare_rn_library_targets(ctx, rn_manifest, None, &BTreeSet::new())?;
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
    fingerprint: &str,
    nitro_modules: Vec<String>,
    xtool_bin: &Path,
    swift_path: &str,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<BareRnBuildReport, XdevError> {
    let triple_opt = target.is_simulator().then(|| target.triple());
    reset_generated(app_root, "xtool")?;
    run_xtool_build_for_triple(
        xtool_bin,
        app_root.path(),
        swift_path,
        options.configuration,
        triple_opt,
    )?;
    let built_app_path = app_root
        .path()
        .join("xtool")
        .join(format!("{app_name}.app"));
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
        verify_bare_rn_gates(app_root, &built_app_path, app_name, target)?;
    let app_bundle_path = cache_app_path(build_root.path(), fingerprint, app_name)?;
    copy_app_bundle_to(&built_app_path, &app_bundle_path)?;
    let sim_out = install_bare_rn_artifact(
        target,
        sim_install,
        should_install,
        xtool_bin,
        &app_bundle_path,
        bundle_id,
        options,
        swift_path,
        before_launch,
    )?;
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&app_bundle_path, out_path)?;
    }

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
    xtool_bin: &Path,
    artifact_path: &Path,
    bundle_id: &str,
    options: &RunIosOptions,
    swift_path: &str,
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
    install_and_launch_app_with_hook(
        xtool_bin,
        artifact_path,
        bundle_id,
        &options.device,
        swift_path,
        &[],
        before_launch,
    )?;
    Ok(SimLaunchOutcome::default())
}

fn stage_nitro_interop_bridges(
    app_root: &SafeOutputRoot,
    rn_manifest: &RnAutolinkingManifest,
    platform_dir_suffix: &str,
) -> Result<Vec<String>, XdevError> {
    let mut staged = Vec::new();
    for (pkg_name, dep) in &rn_manifest.dependencies {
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
    project_dir: &Path,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    target: LinuxBuildTarget,
    packager_host: Option<String>,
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
        xtool_version: probe.xtool_version.clone(),
        excluded_modules: Vec::new(),
        extra_native_dirs: Vec::new(),
    };
    Ok(compute_native_fingerprint(project_dir, &ctx)?.sha256)
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies cached bare RN .app bundle and routes simctl or USB install"
)]
fn reuse_cached_bare_rn_build(
    options: &RunIosOptions,
    hit: &CachedBuildEntry,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    xtool_bin: &Path,
    swift_path: &str,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<BareRnBuildReport, XdevError> {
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
            install_and_launch_app_with_hook(
                xtool_bin,
                &hit.app_bundle_path,
                &hit.bundle_identifier,
                &options.device,
                swift_path,
                &[],
                before_launch,
            )?;
            SimLaunchOutcome::default()
        }
    } else {
        SimLaunchOutcome::default()
    };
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
    })
}

fn record_bare_rn_cache(
    cache: &mut NativeBuildCache,
    cache_path: &Path,
    report: &BareRnBuildReport,
) -> Result<(), XdevError> {
    cache.entries.insert(
        report.fingerprint.clone(),
        CachedBuildEntry {
            fingerprint: report.fingerprint.clone(),
            app_name: report.app_name.clone(),
            bundle_identifier: report.bundle_identifier.clone(),
            app_bundle_path: report.app_bundle_path.clone(),
            signed: report.installed || report.simulator,
        },
    );
    cache.save_atomic(cache_path)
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
    project_dir: &Path,
    options: &RunIosOptions,
    bundle_out: &Path,
    assets_dir: &Path,
) -> Result<(), XdevError> {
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
    let local_bin = project_dir.join("node_modules/.bin/react-native");
    let bundle_s = bundle_out.to_string_lossy().into_owned();
    let assets_s = assets_dir.to_string_lossy().into_owned();
    if local_bin.is_file() {
        run_checked_cmd(
            &local_bin,
            &[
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
            ],
            project_dir,
            &[],
        )
    } else {
        let cli_js = resolve_node_package_root(node_bin, project_dir, "react-native/package.json")?
            .join("cli.js");
        run_checked_cmd(
            node_bin,
            &[
                &cli_js.to_string_lossy(),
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
            ],
            project_dir,
            &[],
        )
    }
}

fn fetch_bare_rn_frameworks(
    rn_version: &str,
    hermes_version: &str,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
    env: &EnvSnapshot,
) -> Result<CoreFrameworkPaths, XdevError> {
    let base_url = resolve_maven_base_url(env.xdev_maven_base_url.as_deref());
    let specs = maven_artifact_urls_with_base(&base_url, rn_version, hermes_version, config);
    let policy = artifact_fetch_policy(env);
    let fetched = fetch_maven_artifact_set(&specs, cache_dir, frameworks_dir, config, &policy)?;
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
) -> Result<(String, PathBuf, String, String), XdevError> {
    let target =
        discover_configured_target(project_ios, requested_scheme, None, "16.4", configuration)?;
    Ok((
        target.app_name,
        target.app_ios_src,
        target.bundle_id,
        target.deployment_target,
    ))
}

fn copy_app_sources_and_objc_helper(
    app_root: &SafeOutputRoot,
    project_ios: &Path,
    app_ios_src: &Path,
    app_name: &str,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    core_fw: &CoreFrameworkPaths,
    merged: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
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
                app_root.write_if_changed(&swift_dir.join(entry.file_name()), &bytes)?;
            }
            Some("m" | "mm" | "c" | "cpp" | "cc") => {
                objc_count += 1;
                let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                app_root
                    .write_if_changed(&objc_dir.join("native").join(entry.file_name()), &bytes)?;
            }
            Some("h" | "hpp") => {
                let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                app_root.write_if_changed(&objc_inc.join(entry.file_name()), &bytes)?;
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
        emit_app_objc_helper_target(
            app_root,
            &swift_dir,
            swift_count,
            &objc_name,
            &objc_inc,
            header_bridge,
            core_fw,
            merged,
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "emits AppObjC helper target under 70 lines"
)]
fn emit_app_objc_helper_target(
    app_root: &SafeOutputRoot,
    swift_dir: &Path,
    swift_count: usize,
    objc_name: &str,
    objc_inc: &Path,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    core_fw: &CoreFrameworkPaths,
    merged: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let mod_name = objc_name.replace('-', "_");
    app_root.write_if_changed(
        &objc_inc.join("module.modulemap"),
        format!("module {mod_name} {{\n  umbrella \".\"\n  export *\n}}\n").as_bytes(),
    )?;
    let c_flags = vec![
        "-ivfsoverlay".to_owned(),
        header_bridge.vfs_yaml_path.to_string_lossy().into_owned(),
        format!("-I{}", header_bridge.react_headers_dir.display()),
        format!("-I{}", core_fw.react_dependencies.join("Headers").display()),
        format!("-I{}", header_bridge.react_forwarding_dir.display()),
        format!("-I{}", objc_inc.display()),
        "-DRCT_NEW_ARCH_ENABLED=1".to_owned(),
    ];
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
        app_root.write_if_changed(
            &swift_dir.join("EntryStub.swift"),
            format!("@_exported import {mod_name}\n").as_bytes(),
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "stages bare RN Info.plist, main.jsbundle, bundle assets, and ip.txt cleanly"
)]
fn stage_bare_rn_resources(
    app_root: &SafeOutputRoot,
    app_ios_src: &Path,
    app_name: &str,
    bundle_id: &str,
    js_bundle: &Path,
    assets_dir: &Path,
    embed_js: bool,
    metro_port: u16,
    packager_host: Option<&str>,
    darwin_sdk_version: Option<&str>,
    is_simulator: bool,
) -> Result<Vec<String>, XdevError> {
    let raw_plist = fs::read(app_ios_src.join("Info.plist"))
        .map_err(|err| XdevError::io(&app_ios_src.join("Info.plist"), &err))?;
    let vars = BTreeMap::from([
        ("DEVELOPMENT_LANGUAGE".to_owned(), "en".to_owned()),
        ("EXECUTABLE_NAME".to_owned(), app_name.to_owned()),
        ("PRODUCT_MODULE_NAME".to_owned(), app_name.to_owned()),
        ("PRODUCT_BUNDLE_IDENTIFIER".to_owned(), bundle_id.to_owned()),
        ("PRODUCT_NAME".to_owned(), app_name.to_owned()),
        ("PRODUCT_BUNDLE_PACKAGE_TYPE".to_owned(), "APPL".to_owned()),
        ("RCT_METRO_PORT".to_owned(), metro_port.to_string()),
    ]);
    let mut prepared = prepare_ios_info_plist(&raw_plist, &vars, &[1])?;
    if let Some(sdk_ver) = darwin_sdk_version {
        prepared = stamp_ios_sdk_info_plist(&prepared, sdk_ver, is_simulator)?;
    }
    app_root.write_if_changed(&app_root.path().join("Info.plist"), &prepared)?;

    reset_generated(app_root, "Resources")?;
    let res_dir = app_root.path().join("Resources");
    let mut staged = Vec::new();
    if embed_js {
        require_bundle(js_bundle)?;
        let bytes = fs::read(js_bundle).map_err(|err| XdevError::io(js_bundle, &err))?;
        app_root.write_if_changed(&res_dir.join("main.jsbundle"), &bytes)?;
        staged.push("Resources/main.jsbundle".to_owned());
        let nested_assets = assets_dir.join("assets");
        if nested_assets.is_dir() {
            copy_bare_assets_tree(
                app_root,
                &nested_assets,
                &res_dir.join("assets"),
                &mut staged,
            )?;
        }
    }
    if let Some(host) = packager_host {
        app_root.write_if_changed(&res_dir.join("ip.txt"), format!("{host}\n").as_bytes())?;
        staged.push("Resources/ip.txt".to_owned());
    }
    Ok(staged)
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
            app_root.write_if_changed(&dst_root.join(rel), &bytes)?;
            staged.push(format!(
                "Resources/assets/{}",
                rel.to_string_lossy().replace('\\', "/")
            ));
        }
    }
    Ok(())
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
    merged: GeneratedTargetSet,
    resources: &[String],
) -> Result<(), XdevError> {
    let mut binaries = BTreeMap::new();
    for (name, path) in [
        ("React", &core_fw.react),
        ("ReactNativeDependencies", &core_fw.react_dependencies),
        ("hermesvm", &core_fw.hermes),
    ] {
        binaries.insert(
            name.to_owned(),
            relative_path(app_root.path(), path)
                .to_string_lossy()
                .into_owned(),
        );
    }
    for (name, path) in &merged.binary_targets {
        binaries.insert(
            name.clone(),
            relative_path(app_root.path(), path)
                .to_string_lossy()
                .into_owned(),
        );
    }

    let mut deps: Vec<String> = binaries.keys().cloned().collect();
    for dep in &merged.app_dependencies {
        if !deps.contains(dep) {
            deps.push(dep.clone());
        }
    }
    let mut swift_flags = vec![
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
    swift_flags.extend(merged.app_swift_flags);

    let mut linker_flags = if target.is_simulator() {
        vec!["-Xlinker".to_owned(), "-adhoc_codesign".to_owned()]
    } else {
        Vec::new()
    };
    linker_flags.extend(merged.app_linker_flags);
    let remote_pkgs = deduplicate_remote_package_clauses(&merged.remote_packages);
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
    let provider = app_root
        .path()
        .join("Sources/ReactCodegen/RCTThirdPartyComponentsProvider.mm");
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
}
