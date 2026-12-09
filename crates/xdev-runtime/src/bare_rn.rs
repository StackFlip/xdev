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
use std::process::{Command, Stdio};

use xdev_core::autolinking::{RnAutolinkingManifest, parse_rn_autolinking};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, FingerprintContext, NativeBuildCache, compute_native_fingerprint,
};
use xdev_core::macho::{
    FabricAuditReport, RpathAuditReport, verify_app_rpath_dependencies, verify_fabric_components,
};
use xdev_core::model::{
    BuildCachePolicy, BuildConfiguration, BundlerPolicy, DeviceSelector, InstallPolicy,
    ProjectKind, RunIosOptions,
};
use xdev_core::overlay::{
    SafeOutputRoot, prepare_react_header_bridge, relative_path, render_app_package_swift,
    render_xtool_yml, write_swift_interop_headers,
};
use xdev_core::pbxproj::read_pbxproj;
use xdev_core::plist_util::prepare_ios_info_plist;

use crate::artifacts::{ensure_artifact_extracted, maven_artifact_urls, resolve_hermes_version};
use crate::expo_targets::{
    BuildContext, CoreFrameworkPaths, GeneratedTargetSet, collect_header_dirs,
    prepare_codegen_targets, prepare_rn_library_targets,
};
use crate::toolchain::{EnvSnapshot, ToolchainProbe, child_stderr_stdio};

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
    /// Whether the app was signed and installed onto a USB device.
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
    let derived_header = app_root
        .path()
        .join(".build/out/Intermediates.noindex/GeneratedModuleMaps-iphoneos")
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
    let (swift_bin, swift_cpp_inc, xtool_bin, node_bin) = require_bare_rn_tools(probe)?;
    let build_dir = env
        .xdev_build_dir
        .clone()
        .unwrap_or_else(|| options.project_dir.join(".xdev/build"));
    let build_root = SafeOutputRoot::open_or_create(&build_dir)?;
    let cache_dir = resolve_bare_rn_cache_dir(env, build_root.path());
    let frameworks_dir = build_root.path().join("frameworks");
    let fp_cache_path = build_root.path().join("fingerprint-cache.json");

    let fingerprint = compute_bare_rn_fingerprint(&options.project_dir, options, probe)?;
    let mut fp_cache = NativeBuildCache::load_or_empty(&fp_cache_path)?;
    let swift_path = prepend_path_dir(swift_bin, &env.path);
    let should_install = options.install == InstallPolicy::Install
        && options.device != DeviceSelector::GenericBuildOnly;

    if options.build_cache == BuildCachePolicy::Reuse
        && let Some(hit) = fp_cache.lookup_valid(&fingerprint)
    {
        return reuse_cached_bare_rn_build(hit, xtool_bin, &swift_path, should_install);
    }

    let rn_root = resolve_rn_root(node_bin, &options.project_dir)?;
    let rn_version = read_pkg_version(&rn_root)?;
    let rn_minor = rn_version.split('.').nth(1).unwrap_or("0").to_owned();
    let hermes_version = resolve_hermes_version(&rn_root)?;

    let (rn_manifest, rn_raw) = run_rn_cli_config(node_bin, &options.project_dir)?;
    let codegen_dir = build_root.path().join("codegen");
    run_bare_rn_codegen(
        node_bin,
        &options.project_dir,
        &rn_root,
        &codegen_dir,
        &rn_raw,
    )?;

    let js_bundle = build_root.path().join("main.jsbundle");
    let assets_dir = build_root.path().join("bundle-assets");
    bundle_bare_rn_js(
        node_bin,
        &options.project_dir,
        options,
        &js_bundle,
        &assets_dir,
    )?;

    let core_fw = fetch_bare_rn_frameworks(
        &rn_version,
        &hermes_version,
        &cache_dir,
        &frameworks_dir,
        options.configuration,
    )?;
    let header_bridge = prepare_react_header_bridge(&build_root, &core_fw.react)?;

    let mut report = assemble_and_build_bare_rn(
        options,
        &build_root,
        &frameworks_dir,
        &codegen_dir,
        &rn_manifest,
        &core_fw,
        &header_bridge,
        &js_bundle,
        swift_cpp_inc,
        xtool_bin,
        &swift_path,
        &rn_minor,
        env.packager_hostname.as_deref(),
        should_install,
    )?;
    fingerprint.clone_into(&mut report.fingerprint);
    record_bare_rn_cache(&mut fp_cache, &fp_cache_path, &report)?;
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
    swift_cpp_inc: &Path,
    xtool_bin: &Path,
    swift_path: &str,
    rn_minor: &str,
    packager_host: Option<&str>,
    should_install: bool,
) -> Result<BareRnBuildReport, XdevError> {
    let app_root = SafeOutputRoot::open_or_create(&build_root.path().join("app"))?;
    let project_ios = options.project_dir.join("ios");
    let (app_name, app_ios_src, bundle_id, deployment_target) =
        discover_bare_rn_target(&project_ios, options.scheme.as_deref())?;

    let react_header_subdirs = collect_header_dirs(&header_bridge.react_headers_dir)?;
    let installed_rn_packages: BTreeSet<String> =
        rn_manifest.dependencies.keys().cloned().collect();
    let ctx = BuildContext {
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
        installed_rn_packages: &installed_rn_packages,
    };

    let mut merged = prepare_codegen_targets(&ctx)?;
    let rn_targets = prepare_rn_library_targets(&ctx, rn_manifest, None)?;
    merged.targets.extend(rn_targets.targets);
    merged.app_dependencies.extend(rn_targets.app_dependencies);
    merged.binary_targets.extend(rn_targets.binary_targets);
    merged.remote_packages.extend(rn_targets.remote_packages);
    merged.app_swift_flags.extend(rn_targets.app_swift_flags);
    merged.pending_packages.extend(rn_targets.pending_packages);

    let nitro_modules = stage_nitro_interop_bridges(&app_root, rn_manifest)?;
    copy_app_sources(&app_root, &app_ios_src, &app_name)?;
    let resources = stage_bare_rn_resources(
        &app_root,
        &app_ios_src,
        &app_name,
        &bundle_id,
        js_bundle,
        options.port,
        packager_host,
    )?;
    write_bare_rn_manifests(
        &app_root,
        &app_name,
        &bundle_id,
        &deployment_target,
        core_fw,
        header_bridge,
        merged,
        &resources,
    )?;

    run_xtool_cmd(xtool_bin, &["dev", "build"], app_root.path(), swift_path)?;
    let app_bundle_path = app_root
        .path()
        .join("xtool")
        .join(format!("{app_name}.app"));
    let (rpath_audit, fabric_audit) = verify_bare_rn_gates(&app_root, &app_bundle_path, &app_name)?;
    if should_install {
        run_xtool_cmd(xtool_bin, &["dev", "run"], app_root.path(), swift_path)?;
    }

    Ok(BareRnBuildReport {
        app_name,
        bundle_identifier: bundle_id,
        app_bundle_path,
        fingerprint: String::new(),
        cache_hit: false,
        nitro_modules,
        rpath_audit,
        fabric_audit,
        installed: should_install,
    })
}

fn stage_nitro_interop_bridges(
    app_root: &SafeOutputRoot,
    rn_manifest: &RnAutolinkingManifest,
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
            let plan = prepare_nitro_module_interop(app_root, pod_stem)?;
            staged.push(plan.module_name);
        }
    }
    Ok(staged)
}

fn require_bare_rn_tools(
    probe: &ToolchainProbe,
) -> Result<(&Path, &Path, &Path, &Path), XdevError> {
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
    let node_bin = probe
        .node_bin
        .as_deref()
        .ok_or_else(|| XdevError::new(ErrorCode::ProjectNotFound, "node not found on PATH"))?;
    Ok((swift_bin, swift_inc, xtool_bin, node_bin))
}

fn resolve_bare_rn_cache_dir(env: &EnvSnapshot, build_root: &Path) -> PathBuf {
    if let Some(explicit) = &env.xdev_cache_dir {
        return explicit.clone();
    }
    if let Some(xtb) = &env.xtoolbox_home {
        return xtb.join("cache/xdev");
    }
    if let Some(home) = &env.home {
        return home.join(".cache/xdev");
    }
    build_root.join("cache")
}

fn compute_bare_rn_fingerprint(
    project_dir: &Path,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
) -> Result<String, XdevError> {
    let ctx = FingerprintContext {
        kind: ProjectKind::BareReactNative,
        configuration: options.configuration,
        scheme: options.scheme.clone(),
        metro_port: Some(options.port),
        packager_host: None,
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

fn reuse_cached_bare_rn_build(
    hit: &CachedBuildEntry,
    xtool_bin: &Path,
    swift_path: &str,
    should_install: bool,
) -> Result<BareRnBuildReport, XdevError> {
    let rpath_audit = verify_app_rpath_dependencies(&hit.app_bundle_path, &hit.app_name)?;
    if should_install && let Some(pkg_dir) = hit.app_bundle_path.parent().and_then(Path::parent) {
        run_xtool_cmd(xtool_bin, &["dev", "run"], pkg_dir, swift_path)?;
    }
    Ok(BareRnBuildReport {
        app_name: hit.app_name.clone(),
        bundle_identifier: hit.bundle_identifier.clone(),
        app_bundle_path: hit.app_bundle_path.clone(),
        fingerprint: hit.fingerprint.clone(),
        cache_hit: true,
        nitro_modules: Vec::new(),
        rpath_audit,
        fabric_audit: None,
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
        },
    );
    cache.save_atomic(cache_path)
}

fn resolve_rn_root(node_bin: &Path, project_dir: &Path) -> Result<PathBuf, XdevError> {
    let pkg = project_dir.join("package.json");
    let script = format!(
        "const p=require('node:path'); const r=require('node:module').createRequire({:?}); console.log(p.dirname(r.resolve('react-native/package.json')));",
        pkg.to_string_lossy()
    );
    let out = capture_cmd(node_bin, &["-e", &script], project_dir)?;
    Ok(PathBuf::from(String::from_utf8_lossy(&out).trim()))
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
        capture_cmd(&local_bin, &["config"], project_dir)?
    } else {
        let cli_js = resolve_rn_root(node_bin, project_dir)?.join("cli.js");
        capture_cmd(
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
    run_cmd(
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
        run_cmd(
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
        )
    } else {
        let cli_js = resolve_rn_root(node_bin, project_dir)?.join("cli.js");
        run_cmd(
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
        )
    }
}

fn fetch_bare_rn_frameworks(
    rn_version: &str,
    hermes_version: &str,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
) -> Result<CoreFrameworkPaths, XdevError> {
    let specs = maven_artifact_urls(rn_version, hermes_version, config);
    let (react, _) =
        ensure_artifact_extracted(&specs.react_core, cache_dir, frameworks_dir, config)?;
    let (react_dependencies, _) =
        ensure_artifact_extracted(&specs.react_dependencies, cache_dir, frameworks_dir, config)?;
    let (hermes, _) = ensure_artifact_extracted(&specs.hermes, cache_dir, frameworks_dir, config)?;
    Ok(CoreFrameworkPaths {
        react,
        react_dependencies,
        hermes,
        expo_jsi: None,
        expo_core: None,
    })
}

fn discover_bare_rn_target(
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
    let chosen = pbx_meta.as_ref().and_then(|m| {
        requested_scheme
            .and_then(|req| m.app_targets.iter().find(|t| t.name == req))
            .or_else(|| m.app_targets.first())
    });
    let app_name = chosen.map_or_else(|| "App".to_owned(), |t| t.name.clone());
    let debug = chosen.and_then(|t| t.configurations.get("Debug"));
    let bundle_id = debug
        .and_then(|c| c.bundle_identifier.clone())
        .unwrap_or_else(|| format!("dev.stackflip.{}", app_name.to_ascii_lowercase()));
    let deployment = debug
        .and_then(|c| c.deployment_target.clone())
        .or_else(|| pbx_meta.and_then(|m| m.project_deployment_target))
        .unwrap_or_else(|| "16.4".to_owned());
    let app_ios_src = project_ios.join(&app_name);
    if !app_ios_src.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("bare RN iOS source dir missing: {}", app_ios_src.display()),
        ));
    }
    Ok((app_name, app_ios_src, bundle_id, deployment))
}

fn copy_app_sources(
    app_root: &SafeOutputRoot,
    app_ios_src: &Path,
    app_name: &str,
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
    Ok(())
}

fn stage_bare_rn_resources(
    app_root: &SafeOutputRoot,
    app_ios_src: &Path,
    app_name: &str,
    bundle_id: &str,
    js_bundle: &Path,
    metro_port: u16,
    packager_host: Option<&str>,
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
    let prepared = prepare_ios_info_plist(&raw_plist, &vars, &[1])?;
    app_root.write_if_changed(&app_root.path().join("Info.plist"), &prepared)?;

    let res_dir = app_root.path().join("Resources");
    let mut staged = Vec::new();
    if js_bundle.is_file() {
        let bytes = fs::read(js_bundle).map_err(|err| XdevError::io(js_bundle, &err))?;
        app_root.write_if_changed(&res_dir.join("main.jsbundle"), &bytes)?;
        staged.push("Resources/main.jsbundle".to_owned());
    }
    if let Some(host) = packager_host {
        app_root.write_if_changed(&res_dir.join("ip.txt"), format!("{host}\n").as_bytes())?;
        staged.push("Resources/ip.txt".to_owned());
    }
    Ok(staged)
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

    let remote_pkgs: Vec<String> = merged.remote_packages.into_iter().collect();
    let pkg = render_app_package_swift(
        app_name,
        deployment_target,
        &remote_pkgs,
        &binaries,
        &merged.targets,
        &deps,
        &swift_flags,
    );
    app_root.write_if_changed(&app_root.path().join("Package.swift"), pkg.as_bytes())?;
    let yml = render_xtool_yml(bundle_id, Some("Info.plist"), None, resources);
    app_root.write_if_changed(&app_root.path().join("xtool.yml"), yml.as_bytes())?;
    Ok(())
}

fn verify_bare_rn_gates(
    app_root: &SafeOutputRoot,
    app_bundle_path: &Path,
    app_name: &str,
) -> Result<(RpathAuditReport, Option<FabricAuditReport>), XdevError> {
    let rpath = verify_app_rpath_dependencies(app_bundle_path, app_name)?;
    if !rpath.missing_libraries.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "bare RN Link Verification Gate failed: missing @rpath libraries: {}",
                rpath.missing_libraries.join(", ")
            ),
        ));
    }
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

fn prepend_path_dir(bin: &Path, existing: &str) -> String {
    let dir = bin.parent().unwrap_or(bin).display();
    format!("{dir}:{existing}")
}

fn run_cmd(program: &Path, args: &[&str], cwd: &Path) -> Result<(), XdevError> {
    let status = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(child_stderr_stdio())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| {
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

fn run_xtool_cmd(
    xtool_bin: &Path,
    args: &[&str],
    cwd: &Path,
    swift_path: &str,
) -> Result<(), XdevError> {
    let status = Command::new(xtool_bin)
        .args(args)
        .current_dir(cwd)
        .env("PATH", swift_path)
        .stdin(Stdio::null())
        .stdout(child_stderr_stdio())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| {
            XdevError::new(ErrorCode::IoError, format!("failed running xtool: {err}"))
        })?;
    if !status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("xtool {args:?} exited with status {status}"),
        ));
    }
    Ok(())
}

fn capture_cmd(program: &Path, args: &[&str], cwd: &Path) -> Result<Vec<u8>, XdevError> {
    let out = Command::new(program)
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
    if !out.status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "{} failed: {}",
                program.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(out.stdout)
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
}
