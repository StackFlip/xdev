//! End-to-end Stage 1 Linux Expo build, Mach-O Link Verification Gates, and USB install runner.
//!
//! Orchestrates `expo prebuild`, `expo-modules-autolinking`, React Native codegen, SDK 58+ Linux
//! `@ExpoModule` scanning, Maven XCFramework fetching, `ExpoModulesJSI` cross-build + ABI gate,
//! isolated Header Overlays (`SafeOutputRoot`), `xtool dev build`, pure-Rust Mach-O `@rpath` +
//! Fabric verification, and optional `xtool dev run` USB installation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use xdev_core::autolinking::{
    EXPO_LINUX_PROVIDER_SCRIPT, ExpoAutolinkingManifest, RnAutolinkingManifest,
    parse_expo_autolinking, parse_rn_autolinking,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, FingerprintContext, NativeBuildCache, compute_native_fingerprint,
    fingerprint_app_dir,
};
use xdev_core::macho::{
    ExpoJsiAbiReport, FabricAuditReport, RpathAuditReport, verify_app_rpath_dependencies,
    verify_expo_jsi_abi, verify_fabric_components,
};
use xdev_core::model::{
    BuildCachePolicy, BuildConfiguration, BundlerPolicy, DeviceSelector, InstallPolicy,
    MetroHostMode, ProjectKind, RebundlePolicy, RunIosOptions,
};
use xdev_core::overlay::{
    SafeOutputRoot, clean_swiftinterface, prepare_react_header_bridge, relative_path,
    render_app_package_swift, render_xtool_yml, transform_expo_jsi_java_script_error,
};
use xdev_core::pbxproj::read_pbxproj;
use xdev_core::plist_util::{build_bundle_info_plist, build_xcframework_info_plist};

use crate::artifacts::{
    extract_tar_gz_safely, fetch_maven_artifact_set, maven_artifact_urls_with_base,
    resolve_hermes_version, resolve_maven_base_url,
};
use crate::build_common::{
    artifact_fetch_policy, capture_checked_cmd, copy_app_bundle_to, copy_dir_recursive,
    install_and_launch_app, prepend_swift_path, resolve_build_root, resolve_shared_cache_dir,
    resolve_shared_frameworks_dir, run_checked_cmd, run_xtool_build, run_xtool_dev_run,
    xtool_configuration_flag,
};
use crate::expo_resources::{ResourceStageRequest, stage_expo_app_resources};
use crate::expo_targets::{
    BuildContext, CoreFrameworkPaths, GeneratedTargetSet, collect_header_dirs,
    prepare_codegen_targets, prepare_expo_bootstrap_targets, prepare_expo_module_targets,
    prepare_rn_library_targets,
};
use crate::metro::resolve_advertise_host;
use crate::toolchain::{DarwinSdkInfo, EnvSnapshot, ToolchainProbe};

/// Default Expo dev-only modules excluded when building a standalone offline embedded bundle.
const DEFAULT_STANDALONE_EXCLUDES: [&str; 4] = [
    "expo-dev-client",
    "expo-dev-launcher",
    "expo-dev-menu",
    "expo-dev-menu-interface",
];

/// Structured report emitted after a Stage 1 Linux Expo build (and optional USB install).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LinuxExpoBuildReport {
    /// Target iOS application name (for example `MedMate`).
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
    /// Whether the app was signed and installed onto a USB device.
    pub installed: bool,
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
    let (swift_bin, swift_cpp_inc, xtool_bin, node_bin, sdk) = require_linux_toolchain(probe)?;
    let (build_root, cache_dir, frameworks_dir, fp_cache_path) =
        open_expo_build_dirs(&options.project_dir, env)?;
    let (expo_root, rn_root, autolinking_root) =
        resolve_expo_and_rn_roots(node_bin, &options.project_dir)?;
    ensure_ios_prebuild(node_bin, &options.project_dir, &expo_root)?;

    let excludes = compute_excluded_expo_modules(options, env);
    let packager_host = resolve_expo_packager_host(options, env);
    let fingerprint = compute_expo_fingerprint(
        &options.project_dir,
        options,
        probe,
        &excludes,
        packager_host.clone(),
    )?;
    let mut fp_cache = NativeBuildCache::load_or_empty(&fp_cache_path)?;
    if options.build_cache == BuildCachePolicy::Reuse
        && let Some(hit) = fp_cache.lookup_valid(&fingerprint)
    {
        return reuse_cached_expo_build(
            options,
            hit,
            &build_root,
            &expo_root,
            node_bin,
            xtool_bin,
            swift_bin,
            env,
        );
    }

    build_and_record_expo_app(
        options,
        probe,
        env,
        &build_root,
        &cache_dir,
        &frameworks_dir,
        &fp_cache_path,
        &mut fp_cache,
        &expo_root,
        &rn_root,
        autolinking_root.as_deref(),
        swift_bin,
        swift_cpp_inc,
        xtool_bin,
        node_bin,
        sdk,
        &fingerprint,
        packager_host.as_deref(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinates JS codegen, Maven fetch, ExpoModulesJSI cross-build, and app assembly"
)]
fn build_and_record_expo_app(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    build_root: &SafeOutputRoot,
    cache_dir: &Path,
    frameworks_dir: &Path,
    fp_cache_path: &Path,
    fp_cache: &mut NativeBuildCache,
    expo_root: &Path,
    rn_root: &Path,
    autolinking_root: Option<&Path>,
    swift_bin: &Path,
    swift_cpp_inc: &Path,
    xtool_bin: &Path,
    node_bin: &Path,
    sdk: &DarwinSdkInfo,
    fingerprint: &str,
    packager_host: Option<&str>,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let rn_version = read_package_version(rn_root)?;
    let rn_minor = rn_version.split('.').nth(1).unwrap_or("0").to_owned();
    let hermes_version = resolve_hermes_version(rn_root)?;
    let js_stage = prepare_js_and_codegen(node_bin, build_root, expo_root, rn_root, options, env)?;
    let base_fw = fetch_maven_core_frameworks(
        &rn_version,
        &hermes_version,
        cache_dir,
        frameworks_dir,
        options.configuration,
        env,
    )?;
    let header_bridge = prepare_react_header_bridge(build_root, &base_fw.react)?;
    let expo_core = build_and_verify_expo_core(
        build_root,
        frameworks_dir,
        node_bin,
        expo_root,
        rn_root,
        &rn_minor,
        &base_fw,
        &header_bridge,
        swift_bin,
        swift_cpp_inc,
        sdk,
        options.configuration,
        env,
    )?;
    let core_frameworks = CoreFrameworkPaths {
        expo_jsi: expo_core.jsi_xcfw,
        expo_core: expo_core.core_xcfw,
        ..base_fw
    };
    let mut report = assemble_and_compile_app(
        options,
        build_root,
        frameworks_dir,
        &js_stage,
        expo_root,
        autolinking_root,
        &core_frameworks,
        &header_bridge,
        swift_bin,
        swift_cpp_inc,
        xtool_bin,
        node_bin,
        probe.ruby_bin.as_deref(),
        &rn_minor,
        fingerprint,
        packager_host,
        expo_core.jsi_abi,
        env,
    )?;
    record_expo_fingerprint(fp_cache, fp_cache_path, fingerprint, &mut report)?;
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

fn resolve_expo_packager_host(options: &RunIosOptions, env: &EnvSnapshot) -> Option<String> {
    if options.configuration == BuildConfiguration::Release
        || options.bundler == BundlerPolicy::Skip
    {
        return env.packager_hostname.clone();
    }
    Some(resolve_advertise_host(MetroHostMode::Lan, env))
}

fn record_expo_fingerprint(
    fp_cache: &mut NativeBuildCache,
    fp_cache_path: &Path,
    fingerprint: &str,
    report: &mut LinuxExpoBuildReport,
) -> Result<(), XdevError> {
    fingerprint.clone_into(&mut report.fingerprint);
    fp_cache.entries.insert(
        fingerprint.to_owned(),
        CachedBuildEntry {
            fingerprint: fingerprint.to_owned(),
            app_name: report.app_name.clone(),
            bundle_identifier: report.bundle_identifier.clone(),
            app_bundle_path: report.app_bundle_path.clone(),
            signed: report.installed,
        },
    );
    fp_cache.save_atomic(fp_cache_path)
}

fn compute_expo_fingerprint(
    project_dir: &Path,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    excludes: &[String],
    packager_host: Option<String>,
) -> Result<String, XdevError> {
    let ctx = FingerprintContext {
        kind: ProjectKind::Expo,
        configuration: options.configuration,
        scheme: options.scheme.clone(),
        metro_port: Some(options.port),
        packager_host,
        bundler_policy: Some(options.bundler),
        swift_version: probe.swift_version.clone(),
        darwin_sdk_version: probe.darwin_sdk.as_ref().map(|s| s.sdk_version.clone()),
        xdev_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        xtool_version: probe.xtool_version.clone(),
        excluded_modules: excludes.to_vec(),
        extra_native_dirs: Vec::new(),
    };
    Ok(compute_native_fingerprint(project_dir, &ctx)?.sha256)
}

#[expect(
    clippy::too_many_arguments,
    reason = "reuses cached .app with optional rebundle, --output copy, and xtool install"
)]
fn reuse_cached_expo_build(
    options: &RunIosOptions,
    hit: &CachedBuildEntry,
    build_root: &SafeOutputRoot,
    expo_root: &Path,
    node_bin: &Path,
    xtool_bin: &Path,
    swift_bin: &Path,
    env: &EnvSnapshot,
) -> Result<LinuxExpoBuildReport, XdevError> {
    if options.rebundle == RebundlePolicy::UnstableRebundle {
        rebundle_cached_expo_app(
            node_bin,
            build_root,
            expo_root,
            options,
            &hit.app_bundle_path,
        )?;
    }
    let rpath_audit = verify_app_rpath_dependencies(&hit.app_bundle_path, &hit.app_name)?;
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&hit.app_bundle_path, out_path)?;
    }
    let should_install = options.install == InstallPolicy::Install
        && options.device != DeviceSelector::GenericBuildOnly;
    if should_install {
        let swift_path = prepend_swift_path(swift_bin, &env.path);
        install_and_launch_app(
            xtool_bin,
            &hit.app_bundle_path,
            &hit.bundle_identifier,
            &options.device,
            &swift_path,
            &[],
        )?;
    }
    Ok(LinuxExpoBuildReport {
        app_name: hit.app_name.clone(),
        bundle_identifier: hit.bundle_identifier.clone(),
        app_bundle_path: hit.app_bundle_path.clone(),
        fingerprint: hit.fingerprint.clone(),
        cache_hit: true,
        rpath_audit,
        fabric_audit: None,
        expo_jsi_abi: None,
        installed: should_install,
    })
}

fn rebundle_cached_expo_app(
    node_bin: &Path,
    build_root: &SafeOutputRoot,
    expo_root: &Path,
    options: &RunIosOptions,
    cached_app: &Path,
) -> Result<(), XdevError> {
    let js_entry = resolve_js_entry_file(node_bin, &options.project_dir);
    let js_bundle_path = build_root.path().join("main.jsbundle");
    let bundle_assets_dir = build_root.path().join("bundle-assets");
    export_js_bundle_if_needed(
        node_bin,
        &options.project_dir,
        expo_root,
        js_entry.as_deref(),
        options,
        &js_bundle_path,
        &bundle_assets_dir,
    )?;
    if js_bundle_path.is_file() {
        let dst = cached_app.join("main.jsbundle");
        fs::copy(&js_bundle_path, &dst).map_err(|err| XdevError::io(&dst, &err))?;
    }
    let assets_src = bundle_assets_dir.join("assets");
    if assets_src.is_dir() {
        let assets_dst = cached_app.join("assets");
        if assets_dst.exists() {
            fs::remove_dir_all(&assets_dst).map_err(|err| XdevError::io(&assets_dst, &err))?;
        }
        copy_dir_recursive(&assets_src, &assets_dst)?;
    }
    Ok(())
}

struct PreparedJsAndCodegen {
    expo_manifest: ExpoAutolinkingManifest,
    rn_manifest: RnAutolinkingManifest,
    codegen_dir: PathBuf,
    js_bundle_path: PathBuf,
    bundle_assets_dir: PathBuf,
    js_entry_path: Option<PathBuf>,
}

fn prepare_js_and_codegen(
    node_bin: &Path,
    build_root: &SafeOutputRoot,
    expo_root: &Path,
    rn_root: &Path,
    options: &RunIosOptions,
    env: &EnvSnapshot,
) -> Result<PreparedJsAndCodegen, XdevError> {
    let excludes = compute_excluded_expo_modules(options, env);
    let expo_manifest =
        run_expo_autolinking_resolve(node_bin, &options.project_dir, expo_root, &excludes)?;
    let (rn_manifest, rn_manifest_raw) =
        run_rn_autolinking_config(node_bin, &options.project_dir, expo_root)?;

    let codegen_dir = build_root.path().join("codegen");
    run_rn_codegen(
        node_bin,
        &options.project_dir,
        rn_root,
        &codegen_dir,
        &rn_manifest_raw,
    )?;
    run_linux_expo_provider_gen(node_bin, &options.project_dir, &codegen_dir, &expo_manifest)?;

    let js_entry_path = resolve_js_entry_file(node_bin, &options.project_dir);
    let js_bundle_path = build_root.path().join("main.jsbundle");
    let bundle_assets_dir = build_root.path().join("bundle-assets");
    export_js_bundle_if_needed(
        node_bin,
        &options.project_dir,
        expo_root,
        js_entry_path.as_deref(),
        options,
        &js_bundle_path,
        &bundle_assets_dir,
    )?;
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
    env: &EnvSnapshot,
) -> Result<CoreFrameworkPaths, XdevError> {
    let base_url = resolve_maven_base_url(env.xdev_maven_base_url.as_deref());
    let maven_specs = maven_artifact_urls_with_base(&base_url, rn_version, hermes_version, config);
    let fetched = fetch_maven_artifact_set(
        &maven_specs,
        cache_dir,
        frameworks_dir,
        config,
        &artifact_fetch_policy(env),
    )?;
    Ok(CoreFrameworkPaths {
        react: fetched.react_core.0,
        react_dependencies: fetched.react_dependencies.0,
        hermes: fetched.hermes.0,
        expo_jsi: None,
        expo_core: None,
    })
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
    swift_bin: &Path,
    swift_cpp_inc: &Path,
    xtool_bin: &Path,
    node_bin: &Path,
    ruby_bin: Option<&Path>,
    rn_minor: &str,
    fingerprint: &str,
    packager_host: Option<&str>,
    jsi_abi: Option<ExpoJsiAbiReport>,
    env: &EnvSnapshot,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let app_root = SafeOutputRoot::open_or_create(&build_root.path().join("app"))?;
    let project_ios = options.project_dir.join("ios");
    let (app_name, app_ios_src, pbx_bundle_id, deployment_target) =
        discover_app_target(&project_ios, options.scheme.as_deref())?;
    let expo_public_cfg = read_expo_public_config(node_bin, &options.project_dir, expo_root);
    let bundle_id = resolve_effective_bundle_id(expo_public_cfg.as_ref(), pbx_bundle_id);

    let merged = build_merged_expo_targets(
        &options.project_dir,
        &app_root,
        frameworks_dir,
        &project_ios,
        js_stage,
        expo_root,
        autolinking_root,
        core_frameworks,
        header_bridge,
        swift_cpp_inc,
        node_bin,
        ruby_bin,
        rn_minor,
        options.configuration,
    )?;
    stage_all_expo_manifests(
        options,
        &app_root,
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
        node_bin,
        packager_host,
    )?;

    let swift_path_env = prepend_swift_path(swift_bin, &env.path);
    run_xtool_build(
        xtool_bin,
        app_root.path(),
        &swift_path_env,
        options.configuration,
    )?;
    verify_and_install_built_app(
        options,
        build_root,
        &app_root,
        &app_name,
        &bundle_id,
        fingerprint,
        xtool_bin,
        &swift_path_env,
        jsi_abi,
    )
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
    merged: GeneratedTargetSet,
    node_bin: &Path,
    packager_host: Option<&str>,
) -> Result<(), XdevError> {
    copy_app_swift_sources(app_root, app_ios_src, app_name, &js_stage.codegen_dir)?;
    let expo_updates_root =
        resolve_node_pkg_from_base(node_bin, expo_root, "expo-updates/package.json").ok();
    let staged = stage_expo_app_resources(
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
        },
    )?;
    write_app_manifests(
        app_root,
        app_name,
        bundle_id,
        deployment_target,
        core_frameworks,
        header_bridge,
        merged,
        &staged.entries,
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
    swift_cpp_inc: &Path,
    node_bin: &Path,
    ruby_bin: Option<&Path>,
    rn_minor: &str,
    configuration: BuildConfiguration,
) -> Result<GeneratedTargetSet, XdevError> {
    let macro_flags = resolve_expo_macro_plugin_flags(node_bin, expo_root);
    let react_header_subdirs = collect_header_dirs(&header_bridge.react_headers_dir)?;
    let installed_rn_packages: BTreeSet<String> =
        js_stage.rn_manifest.dependencies.keys().cloned().collect();
    let ctx = BuildContext {
        project_dir,
        app_root,
        frameworks_root: frameworks_dir,
        codegen_ios_dir: &js_stage.codegen_dir.join("build/generated/ios"),
        header_bridge,
        react_header_subdirs: &react_header_subdirs,
        core_frameworks,
        swift_cpp_include: swift_cpp_inc,
        macro_plugin_flags: &macro_flags,
        rn_minor,
        configuration,
        project_ios_dir: Some(project_ios),
        ruby_bin,
        installed_rn_packages: &installed_rn_packages,
    };

    let mut merged = GeneratedTargetSet::default();
    merge_targets(&mut merged, prepare_codegen_targets(&ctx)?);
    merge_targets(
        &mut merged,
        prepare_expo_bootstrap_targets(&ctx, expo_root)?,
    );
    merge_targets(
        &mut merged,
        prepare_expo_module_targets(&ctx, &js_stage.expo_manifest)?,
    );
    merge_targets(
        &mut merged,
        prepare_rn_library_targets(&ctx, &js_stage.rn_manifest, autolinking_root)?,
    );
    if !merged.pending_packages.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "native libraries lack SwiftPM or podspec definitions: {}",
                merged.pending_packages.join(", ")
            ),
        ));
    }
    Ok(merged)
}

#[expect(
    clippy::too_many_arguments,
    reason = "writes generated Package.swift and xtool.yml for the assembled app"
)]
fn write_app_manifests(
    app_root: &SafeOutputRoot,
    app_name: &str,
    bundle_id: &str,
    deployment_target: &str,
    core_frameworks: &CoreFrameworkPaths,
    header_bridge: &xdev_core::overlay::ReactHeaderBridge,
    merged: GeneratedTargetSet,
    resources: &[String],
    icon_path: Option<&str>,
) -> Result<(), XdevError> {
    let mut binary_map = BTreeMap::new();
    insert_rel_binary(
        &mut binary_map,
        app_root.path(),
        "React",
        &core_frameworks.react,
    );
    insert_rel_binary(
        &mut binary_map,
        app_root.path(),
        "ReactNativeDependencies",
        &core_frameworks.react_dependencies,
    );
    insert_rel_binary(
        &mut binary_map,
        app_root.path(),
        "hermesvm",
        &core_frameworks.hermes,
    );
    if let Some(jsi) = &core_frameworks.expo_jsi {
        insert_rel_binary(&mut binary_map, app_root.path(), "ExpoModulesJSI", jsi);
    }
    if let Some(core) = &core_frameworks.expo_core {
        insert_rel_binary(&mut binary_map, app_root.path(), "ExpoModulesCore", core);
    }
    for (name, path) in &merged.binary_targets {
        insert_rel_binary(&mut binary_map, app_root.path(), name, path);
    }

    let mut app_deps: Vec<String> = binary_map.keys().cloned().collect();
    for dep in &merged.app_dependencies {
        if !app_deps.contains(dep) {
            app_deps.push(dep.clone());
        }
    }
    let mut app_swift_flags = vec![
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
    app_swift_flags.extend(merged.app_swift_flags);

    let remote_pkgs: Vec<String> = merged.remote_packages.into_iter().collect();
    let pkg_swift = render_app_package_swift(
        app_name,
        deployment_target,
        &remote_pkgs,
        &binary_map,
        &merged.targets,
        &app_deps,
        &app_swift_flags,
    );
    app_root.write_if_changed(&app_root.path().join("Package.swift"), pkg_swift.as_bytes())?;
    let xtool_yml = render_xtool_yml(bundle_id, Some("Info.plist"), icon_path, resources);
    app_root.write_if_changed(&app_root.path().join("xtool.yml"), xtool_yml.as_bytes())?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies Mach-O gates, stages fingerprint/.app output, and runs USB install"
)]
fn verify_and_install_built_app(
    options: &RunIosOptions,
    build_root: &SafeOutputRoot,
    app_root: &SafeOutputRoot,
    app_name: &str,
    bundle_id: &str,
    fingerprint: &str,
    xtool_bin: &Path,
    swift_path_env: &str,
    jsi_abi: Option<ExpoJsiAbiReport>,
) -> Result<LinuxExpoBuildReport, XdevError> {
    let built_app_path = app_root
        .path()
        .join("xtool")
        .join(format!("{app_name}.app"));
    let (rpath_audit, fabric_audit) = verify_expo_gates(app_root, &built_app_path, app_name)?;

    let should_install = options.install == InstallPolicy::Install
        && options.device != DeviceSelector::GenericBuildOnly;
    if should_install {
        run_xtool_dev_run(
            xtool_bin,
            app_root.path(),
            options.configuration,
            &options.device,
            swift_path_env,
        )?;
    }

    let app_bundle_path =
        fingerprint_app_dir(build_root.path(), fingerprint).join(format!("{app_name}.app"));
    copy_app_bundle_to(&built_app_path, &app_bundle_path)?;
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&app_bundle_path, out_path)?;
    }

    Ok(LinuxExpoBuildReport {
        app_name: app_name.to_owned(),
        bundle_identifier: bundle_id.to_owned(),
        app_bundle_path,
        fingerprint: String::new(),
        cache_hit: false,
        rpath_audit,
        fabric_audit,
        expo_jsi_abi: jsi_abi,
        installed: should_install,
    })
}

fn verify_expo_gates(
    app_root: &SafeOutputRoot,
    app_bundle_path: &Path,
    app_name: &str,
) -> Result<(RpathAuditReport, Option<FabricAuditReport>), XdevError> {
    let rpath_audit = verify_app_rpath_dependencies(app_bundle_path, app_name)?;
    if !rpath_audit.missing_libraries.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "Link Verification Gate failed: missing embedded @rpath frameworks: {}",
                rpath_audit.missing_libraries.join(", ")
            ),
        ));
    }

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
    jsi_abi: Option<ExpoJsiAbiReport>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "isolated ExpoModulesJSI cross-build helper with explicit paths"
)]
fn build_and_verify_expo_core(
    build_root: &SafeOutputRoot,
    frameworks_dir: &Path,
    node_bin: &Path,
    expo_root: &Path,
    rn_root: &Path,
    rn_minor: &str,
    base_fw: &CoreFrameworkPaths,
    bridge: &xdev_core::overlay::ReactHeaderBridge,
    swift_bin: &Path,
    swift_cpp_inc: &Path,
    sdk: &DarwinSdkInfo,
    config: BuildConfiguration,
    env: &EnvSnapshot,
) -> Result<ExpoCoreArtifacts, XdevError> {
    let flavor = match config {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let core_pkg =
        resolve_node_pkg_from_base(node_bin, expo_root, "expo-modules-core/package.json")?;
    let core_ver = read_package_version(&core_pkg).unwrap_or_else(|_| "0.0.0".to_owned());
    let core_archive = core_pkg
        .join("prebuilds/output")
        .join(flavor)
        .join("xcframeworks/ExpoModulesCore.tar.gz");
    let core_xcfw = if core_archive.is_file() {
        let core_extract = frameworks_dir.join(format!("ExpoModulesCore-{core_ver}-{flavor}"));
        let xcfw = core_extract.join("ExpoModulesCore.xcframework");
        if !xcfw.join("Info.plist").is_file() {
            extract_tar_gz_safely(&core_archive, &core_extract)?;
        }
        Some(xcfw)
    } else {
        None
    };

    let Ok(jsi_pkg) =
        resolve_node_pkg_from_base(node_bin, expo_root, "expo-modules-jsi/package.json")
    else {
        return Ok(ExpoCoreArtifacts {
            jsi_xcfw: None,
            core_xcfw,
            jsi_abi: None,
        });
    };

    let jsi_xcfw = frameworks_dir.join(format!("ExpoModulesJSI-{flavor}.xcframework"));
    if !jsi_xcfw.join("Info.plist").is_file() {
        compile_expo_jsi_xcframework(
            build_root,
            &jsi_pkg,
            &jsi_xcfw,
            rn_root,
            rn_minor,
            base_fw,
            bridge,
            swift_bin,
            swift_cpp_inc,
            sdk,
            config,
            env,
        )?;
    }

    let jsi_abi = verify_optional_expo_jsi_abi(core_xcfw.as_deref(), &jsi_xcfw)?;
    Ok(ExpoCoreArtifacts {
        jsi_xcfw: Some(jsi_xcfw),
        core_xcfw,
        jsi_abi,
    })
}

fn swiftbuild_platform_dir(config: BuildConfiguration) -> &'static str {
    match config {
        BuildConfiguration::Debug => "Debug-iphoneos",
        BuildConfiguration::Release => "Release-iphoneos",
    }
}

fn verify_optional_expo_jsi_abi(
    core_xcfw: Option<&Path>,
    jsi_xcfw: &Path,
) -> Result<Option<ExpoJsiAbiReport>, XdevError> {
    let Some(core_dir) = core_xcfw else {
        return Ok(None);
    };
    let core_bin = core_dir.join("ios-arm64/ExpoModulesCore.framework/ExpoModulesCore");
    let jsi_bin = jsi_xcfw.join("ios-arm64/ExpoModulesJSI.framework/ExpoModulesJSI");
    if !core_bin.is_file() || !jsi_bin.is_file() {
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
    swift_bin: &Path,
    swift_cpp_inc: &Path,
    sdk: &DarwinSdkInfo,
    config: BuildConfiguration,
    env: &EnvSnapshot,
) -> Result<(), XdevError> {
    let pkg_dir =
        SafeOutputRoot::open_or_create(&build_root.path().join("packages/ExpoModulesJSI"))?;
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
    let platform_dir = swiftbuild_platform_dir(config);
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
        swift_cpp_inc,
        &modulemap_path,
        &products_dir,
    )?;

    let toolset_bin = sdk.bundle_root.join("toolset/bin");
    let combined_path = format!(
        "{}:{}:{}",
        toolset_bin.display(),
        swift_bin.parent().unwrap_or(swift_bin).display(),
        env.path
    );
    let extra_platforms = sdk.bundle_root.join("Developer/Platforms");
    run_checked_cmd(
        swift_bin,
        &[
            "build",
            "--configuration",
            xtool_configuration_flag(config),
            "--build-system",
            "swiftbuild",
            "--triple",
            "arm64-apple-ios",
            "--toolset",
            &sdk.toolset_swb_json.to_string_lossy(),
        ],
        pkg_dir.path(),
        &[
            ("PATH", &combined_path),
            (
                "XCODE_EXTRA_PLATFORM_FOLDERS",
                &extra_platforms.to_string_lossy(),
            ),
        ],
    )?;

    relink_expo_jsi_dylib(&pkg_dir, &products_dir, sdk)?;
    package_expo_jsi_xcframework(&pkg_dir, &products_dir, platform_dir, out_xcfw)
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
    let link_flags = vec![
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
    let rel_react = relative_path(pkg_dir.path(), &base_fw.react);
    let rel_deps = relative_path(pkg_dir.path(), &base_fw.react_dependencies);
    let rel_hermes = relative_path(pkg_dir.path(), &base_fw.hermes);
    let manifest = format!(
        "// swift-tools-version: 6.2\nimport PackageDescription\nlet package = Package(\n  name: \"ExpoModulesJSI\",\n  platforms: [.iOS(\"16.4\")],\n  products: [.library(name: \"ExpoModulesJSI\", type: .dynamic, targets: [\"ExpoModulesJSI\"])],\n  targets: [\n    .binaryTarget(name: \"React\", path: {:?}),\n    .binaryTarget(name: \"ReactNativeDependencies\", path: {:?}),\n    .binaryTarget(name: \"hermesvm\", path: {:?}),\n    .target(name: \"ExpoModulesJSI-Cxx\", dependencies: [\"React\", \"ReactNativeDependencies\", \"hermesvm\"], cxxSettings: [.headerSearchPath(\"include/Public\"), .unsafeFlags({})]),\n    .target(name: \"ExpoModulesJSI\", dependencies: [\"ExpoModulesJSI-Cxx\"], swiftSettings: [.interoperabilityMode(.Cxx), .enableUpcomingFeature(\"NonisolatedNonsendingByDefault\"), .enableUpcomingFeature(\"InferIsolatedConformances\"), .unsafeFlags({})], linkerSettings: [.linkedLibrary(\"c++\"), .unsafeFlags({})])\n  ],\n  swiftLanguageModes: [.v6],\n  cxxLanguageStandard: .cxx20\n)\n",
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
    (cxx_flags, swift_flags)
}

fn relink_expo_jsi_dylib(
    pkg_dir: &SafeOutputRoot,
    products_dir: &Path,
    sdk: &DarwinSdkInfo,
) -> Result<(), XdevError> {
    let dylib_out = products_dir.join("libExpoModulesJSI.dylib");
    let mut ld_args = vec![
        "-dylib".to_owned(),
        "-arch".to_owned(),
        "arm64".to_owned(),
        "-platform_version".to_owned(),
        "ios".to_owned(),
        "16.4".to_owned(),
        sdk.sdk_version.clone(),
        "-syslibroot".to_owned(),
        sdk.sdk_root.to_string_lossy().into_owned(),
        "-L".to_owned(),
        sdk.swift_resources
            .join("iphoneos")
            .to_string_lossy()
            .into_owned(),
        "-L".to_owned(),
        sdk.sdk_root
            .join("usr/lib/swift")
            .to_string_lossy()
            .into_owned(),
    ];
    for lib_dir in &sdk.library_search_paths {
        ld_args.push("-L".to_owned());
        ld_args.push(lib_dir.to_string_lossy().into_owned());
    }
    ld_args.extend([
        "-F".to_owned(),
        products_dir.to_string_lossy().into_owned(),
        "-framework".to_owned(),
        "React".to_owned(),
        "-framework".to_owned(),
        "ReactNativeDependencies".to_owned(),
        "-framework".to_owned(),
        "hermesvm".to_owned(),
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
        sdk.clang_rt_ios.to_string_lossy().into_owned(),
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
) -> Result<(), XdevError> {
    let dylib_out = products_dir.join("libExpoModulesJSI.dylib");
    let xcfw_root = SafeOutputRoot::open_or_create(out_xcfw)?;
    let slice = xcfw_root.path().join("ios-arm64/ExpoModulesJSI.framework");
    let dylib_bytes = fs::read(&dylib_out).map_err(|err| XdevError::io(&dylib_out, &err))?;
    xcfw_root.write_if_changed(&slice.join("ExpoModulesJSI"), &dylib_bytes)?;

    let swift_h = pkg_dir.path().join(
        ".build/out/Intermediates.noindex/GeneratedModuleMaps-iphoneos/ExpoModulesJSI-Swift.h",
    );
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
        ".build/out/Intermediates.noindex/ExpoModulesJSI.build/{platform_dir}/ExpoModulesJSI-t.build/Objects-normal/arm64/ExpoModulesJSI.swiftinterface"
    );
    copy_and_clean_swiftmodule(
        &xcfw_root,
        &products_dir.join("ExpoModulesJSI.swiftmodule"),
        &pkg_dir.path().join(iface_rel),
        &slice.join("Modules/ExpoModulesJSI.swiftmodule"),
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
    let xfwk_plist = build_xcframework_info_plist("ExpoModulesJSI")?;
    xcfw_root.write_if_changed(&xcfw_root.path().join("Info.plist"), &xfwk_plist)?;
    Ok(())
}

fn copy_and_clean_swiftmodule(
    xcfw_root: &SafeOutputRoot,
    swiftmodule_src: &Path,
    raw_iface_path: &Path,
    dest_dir: &Path,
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
        xcfw_root.write_if_changed(
            &dest_dir.join("arm64-apple-ios.swiftinterface"),
            cleaned.as_bytes(),
        )?;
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
                    safe_root.write_if_changed(&out_path, transformed.as_bytes())?;
                } else {
                    let raw = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
                    safe_root.write_if_changed(&out_path, &raw)?;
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
    let expo_root = resolve_node_pkg_from_base(node_bin, project_dir, "expo/package.json")?;
    let rn_root = resolve_node_pkg_from_base(node_bin, project_dir, "react-native/package.json")?;
    let autolinking_root = resolve_node_pkg_from_base(
        node_bin,
        &expo_root,
        "expo-modules-autolinking/package.json",
    )
    .ok();
    Ok((expo_root, rn_root, autolinking_root))
}

fn resolve_node_pkg_from_base(
    node_bin: &Path,
    base_dir: &Path,
    spec: &str,
) -> Result<PathBuf, XdevError> {
    let base_pkg = base_dir.join("package.json");
    let script = format!(
        "const p=require('node:path'); const r=require('node:module').createRequire({:?}); console.log(p.dirname(r.resolve({spec:?})));",
        base_pkg.to_string_lossy()
    );
    let out = capture_checked_cmd(node_bin, &["-e", &script], base_dir)?;
    let trimmed = String::from_utf8_lossy(&out).trim().to_owned();
    if trimmed.is_empty() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "unable to resolve npm package '{spec}' from {}",
                base_dir.display()
            ),
        ));
    }
    Ok(PathBuf::from(trimmed))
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
            "--no-clean",
            "--skip-dependency-update",
            "react,react-native",
        ],
    );
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_checked_cmd(&prog, &refs, project_dir, &[])
}

fn compute_excluded_expo_modules(options: &RunIosOptions, env: &EnvSnapshot) -> Vec<String> {
    if let Some(raw) = &env.exclude_expo {
        return raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if options.bundler == BundlerPolicy::Skip
        || options.configuration == BuildConfiguration::Release
    {
        return DEFAULT_STANDALONE_EXCLUDES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
    }
    Vec::new()
}

fn run_expo_autolinking_resolve(
    node_bin: &Path,
    project_dir: &Path,
    expo_root: &Path,
    excludes: &[String],
) -> Result<ExpoAutolinkingManifest, XdevError> {
    let autolinking_bin =
        resolve_node_pkg_from_base(node_bin, expo_root, "expo-modules-autolinking/package.json")?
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
        resolve_node_pkg_from_base(node_bin, expo_root, "expo-modules-autolinking/package.json")?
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

fn export_js_bundle_if_needed(
    node_bin: &Path,
    project_dir: &Path,
    expo_root: &Path,
    js_entry: Option<&Path>,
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
    let bundle_str = bundle_out.to_string_lossy().into_owned();
    let assets_str = assets_dir.to_string_lossy().into_owned();
    let entry_str = js_entry.map(|p| p.to_string_lossy().into_owned());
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
        "2",
    ];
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
) -> Result<(String, PathBuf, String, String), XdevError> {
    let mut pbx_meta = None;
    if let Ok(entries) = fs::read_dir(project_ios) {
        for entry in entries.flatten() {
            let pbx = entry.path().join("project.pbxproj");
            if pbx.is_file() {
                pbx_meta = Some(read_pbxproj(&pbx)?);
                break;
            }
        }
    }
    let chosen_target = pbx_meta.as_ref().and_then(|meta| {
        requested_scheme
            .and_then(|req| meta.app_targets.iter().find(|t| t.name == req))
            .or_else(|| meta.app_targets.first())
    });

    let app_name = chosen_target.map_or_else(
        || find_app_delegate_folder(project_ios).unwrap_or_else(|| "App".to_owned()),
        |t| t.name.clone(),
    );
    let debug_cfg = chosen_target.and_then(|t| t.configurations.get("Debug"));
    let bundle_id = debug_cfg
        .and_then(|c| c.bundle_identifier.clone())
        .unwrap_or_else(|| format!("dev.stackflip.{}", app_name.to_ascii_lowercase()));
    let deployment = debug_cfg
        .and_then(|c| c.deployment_target.clone())
        .or_else(|| pbx_meta.and_then(|m| m.project_deployment_target))
        .unwrap_or_else(|| "16.4".to_owned());

    let app_ios_src = project_ios.join(&app_name);
    if !app_ios_src.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "iOS app target directory missing: {}",
                app_ios_src.display()
            ),
        ));
    }
    Ok((app_name, app_ios_src, bundle_id, deployment))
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

fn copy_app_swift_sources(
    app_root: &SafeOutputRoot,
    app_ios_src: &Path,
    app_name: &str,
    codegen_dir: &Path,
) -> Result<(), XdevError> {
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
            app_root.write_if_changed(&target_dir.join(entry.file_name()), &bytes)?;
        }
    }
    let provider = codegen_dir.join("ExpoModulesProvider.swift");
    if provider.is_file() {
        let bytes = fs::read(&provider).map_err(|err| XdevError::io(&provider, &err))?;
        app_root.write_if_changed(&target_dir.join("ExpoModulesProvider.swift"), &bytes)?;
    }
    Ok(())
}

fn resolve_expo_macro_plugin_flags(node_bin: &Path, expo_root: &Path) -> Vec<String> {
    let expo_pkg = expo_root.join("package.json");
    let script = format!(
        "const m=require('node:module'); const er=m.createRequire({:?}); const cr=m.createRequire(er.resolve('expo-modules-core/package.json')); console.log(cr('expo-modules-macros').getScannerBinaryPath());",
        expo_pkg.to_string_lossy()
    );
    let Ok(out) = capture_checked_cmd(node_bin, &["-e", &script], expo_root) else {
        return Vec::new();
    };
    let tool = String::from_utf8_lossy(&out).trim().to_owned();
    if tool.is_empty() || !Path::new(&tool).is_file() {
        return Vec::new();
    }
    vec![
        "-Xfrontend".to_owned(),
        "-load-plugin-executable".to_owned(),
        "-Xfrontend".to_owned(),
        format!("{tool}#ExpoModulesMacros"),
    ]
}

fn merge_targets(dest: &mut GeneratedTargetSet, part: GeneratedTargetSet) {
    dest.targets.extend(part.targets);
    dest.app_dependencies.extend(part.app_dependencies);
    dest.binary_targets.extend(part.binary_targets);
    dest.remote_packages.extend(part.remote_packages);
    dest.app_swift_flags.extend(part.app_swift_flags);
    dest.pending_packages.extend(part.pending_packages);
}

fn insert_rel_binary(map: &mut BTreeMap<String, String>, base: &Path, name: &str, path: &Path) {
    let rel = relative_path(base, path);
    map.insert(name.to_owned(), rel.to_string_lossy().into_owned());
}
