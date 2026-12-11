//! Read-only SwiftPM Build Graph planner (`xdev plan`).
//!
//! Inspects any Expo, bare React Native, NitroUI, or SwiftPM project without writing to the
//! target repository and emits the full resolved target matrix, strategy breakdown, remote
//! SwiftPM dependencies, and Native Fingerprint cache status.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::autolinking::{parse_expo_autolinking, parse_rn_autolinking};
use xdev_core::detect::detect_project;
use xdev_core::ecosystem::{
    DotnetIosBuildPlan, FlutterBuildPlan, KmpBuildPlan, RustIosBuildPlan, SwiftBuildPlan,
    XcodebuildCommand, inspect_dotnet_ios_plan, plan_flutter_build, plan_kmp_build,
    plan_rust_ios_build, plan_swift_build,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{NativeBuildCache, NativeFingerprint, compute_native_fingerprint};
use xdev_core::model::{BuildConfiguration, HostPlatform, ProjectKind, ProjectSummary};
use xdev_core::pbxproj::read_pbxproj;

use crate::build_common::default_fingerprint_context;

pub use crate::expo_targets::{ModuleResolutionStrategy, PlannedModule};
use crate::expo_targets::{classify_expo_module, classify_rn_dependency, read_podfile_properties};
use crate::nitro_ui::{NitroUiAppConfig, read_nitro_ui_app_config};
use crate::toolchain::{EnvSnapshot, ToolchainProbe};

/// Maximum ancestor directories inspected when resolving hoisted `node_modules/`.
const NODE_MODULES_ANCESTOR_DEPTH_MAX: usize = 16;

/// Complete read-only Build Graph plan emitted by `xdev plan`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BuildPlanReport {
    /// Project detection summary.
    pub project: ProjectSummary,
    /// Content-hashed Native Fingerprint.
    pub fingerprint: NativeFingerprint,
    /// Whether a verified `.app` bundle already exists in the fingerprint cache.
    pub cache_hit: bool,
    /// Target iOS app name (from `.pbxproj` or `app.json`).
    pub app_name: Option<String>,
    /// Target iOS bundle identifier.
    pub bundle_identifier: Option<String>,
    /// Target iOS deployment version.
    pub deployment_target: Option<String>,
    /// Resolved Expo modules (empty for non-Expo projects).
    pub expo_modules: Vec<PlannedModule>,
    /// Resolved React Native libraries (empty for NitroUI / SwiftPM projects).
    pub rn_libraries: Vec<PlannedModule>,
    /// Parsed NitroUI `app.json` metadata when `project.kind == ProjectKind::NitroUi`.
    pub nitro_ui: Option<NitroUiAppConfig>,
    /// Remote SwiftPM `.package(...)` dependencies required by the build graph.
    pub remote_packages: Vec<String>,
    /// Any native packages lacking a valid build strategy (empty when 100% covered).
    pub pending_packages: Vec<String>,
    /// Resolved `SwiftBuild` plan when `project.kind == ProjectKind::XcodeProject`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swift_build: Option<SwiftBuildPlan>,
    /// Resolved `Flutter` build plan when `project.kind == ProjectKind::Flutter`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flutter: Option<FlutterBuildPlan>,
    /// Resolved `Kotlin` Multiplatform plan when `project.kind == ProjectKind::KotlinMultiplatform`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kmp: Option<KmpBuildPlan>,
    /// Resolved `Rust` iOS plan when `project.kind == ProjectKind::RustIos`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rust_ios: Option<RustIosBuildPlan>,
    /// Resolved `.NET` for `iOS` plan when `project.kind == ProjectKind::DotnetIos`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dotnet_ios: Option<DotnetIosBuildPlan>,
}

/// Computes a 100% read-only Build Graph plan for `project_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] if project detection, autolinking, or fingerprint computation fails.
pub fn plan_project_build(
    project_dir: &Path,
    configuration: BuildConfiguration,
    host: HostPlatform,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<BuildPlanReport, XdevError> {
    let project = detect_project(project_dir, host)?;
    let fp_ctx = default_fingerprint_context(project_dir, project.kind, configuration, probe, env);
    let fingerprint = compute_native_fingerprint(project_dir, &fp_ctx)?;
    let build_dir = env
        .xdev_build_dir
        .clone()
        .unwrap_or_else(|| project_dir.join(".xdev/build"));
    let cache_path = build_dir.join("fingerprint-cache.json");
    let cache_hit = NativeBuildCache::load_or_empty(&cache_path)
        .is_ok_and(|cache| cache.lookup_valid(&fingerprint.sha256).is_some());

    let mut report = BuildPlanReport {
        project,
        fingerprint,
        cache_hit,
        app_name: None,
        bundle_identifier: None,
        deployment_target: None,
        expo_modules: Vec::new(),
        rn_libraries: Vec::new(),
        nitro_ui: None,
        remote_packages: Vec::new(),
        pending_packages: Vec::new(),
        swift_build: None,
        flutter: None,
        kmp: None,
        rust_ios: None,
        dotnet_ios: None,
    };

    populate_kind_specific_plan(project_dir, configuration, probe, &build_dir, &mut report)?;

    Ok(report)
}

fn populate_kind_specific_plan(
    project_dir: &Path,
    configuration: BuildConfiguration,
    probe: &ToolchainProbe,
    build_dir: &Path,
    report: &mut BuildPlanReport,
) -> Result<(), XdevError> {
    match report.project.kind {
        ProjectKind::Expo => {
            populate_pbx_metadata(&project_dir.join("ios"), report);
            if let Some(node) = probe.node_bin.as_deref() {
                populate_expo_plan(node, project_dir, configuration, report)?;
            }
        }
        ProjectKind::BareReactNative => {
            populate_pbx_metadata(&project_dir.join("ios"), report);
            if let Some(node) = probe.node_bin.as_deref() {
                populate_bare_rn_plan(node, project_dir, report)?;
            }
        }
        ProjectKind::NitroUi => {
            populate_nitro_ui_plan(project_dir, report)?;
        }
        ProjectKind::XcodeProject => {
            populate_pbx_metadata(project_dir, report);
            let toolset = probe
                .darwin_sdk
                .as_ref()
                .map(|s| s.toolset_swb_json.as_path());
            let cfg_str = match configuration {
                BuildConfiguration::Debug => "Debug",
                BuildConfiguration::Release => "Release",
            };
            let cmd = XcodebuildCommand {
                configuration: Some(cfg_str.to_owned()),
                sdk: Some("iphoneos".to_owned()),
                ..XcodebuildCommand::default()
            };
            report.swift_build = Some(plan_swift_build(project_dir, &cmd, build_dir, toolset)?);
        }
        ProjectKind::Flutter => {
            populate_pbx_metadata(&project_dir.join("ios"), report);
            let fp = plan_flutter_build(project_dir, configuration)?;
            if report.app_name.is_none() {
                report.app_name = Some(fp.app_name.clone());
            }
            report.flutter = Some(fp);
        }
        ProjectKind::KotlinMultiplatform => {
            let kp = plan_kmp_build(project_dir, configuration)?;
            report.app_name = Some(kp.framework_name.clone());
            report.kmp = Some(kp);
        }
        ProjectKind::RustIos => {
            let shim_dir = build_dir.join("shims/rust");
            let sdk_root = probe.darwin_sdk.as_ref().map(|s| s.sdk_root.as_path());
            let rp = plan_rust_ios_build(project_dir, configuration, false, &shim_dir, sdk_root)?;
            report.app_name = Some(rp.display_name.clone());
            report.bundle_identifier = Some(rp.bundle_identifier.clone());
            report.deployment_target = Some(rp.min_ios.clone());
            report.rust_ios = Some(rp);
        }
        ProjectKind::DotnetIos => {
            populate_dotnet_ios_plan(project_dir, configuration, build_dir, report)?;
        }
        ProjectKind::SwiftPackage => {}
    }
    Ok(())
}

fn populate_dotnet_ios_plan(
    project_dir: &Path,
    configuration: BuildConfiguration,
    build_dir: &Path,
    report: &mut BuildPlanReport,
) -> Result<(), XdevError> {
    let stub_dir = build_dir.join("shims/dotnet/Xcode.app");
    let dp = inspect_dotnet_ios_plan(project_dir, configuration, false, &stub_dir)?;
    if !dp.publish_aot {
        report
            .pending_packages
            .push("dotnet:PublishAot=true".to_owned());
    }
    report.app_name.clone_from(&dp.application_title);
    report.bundle_identifier.clone_from(&dp.application_id);
    report.deployment_target.clone_from(&dp.min_os_version);
    report.dotnet_ios = Some(dp);
    Ok(())
}

fn populate_pbx_metadata(search_dir: &Path, report: &mut BuildPlanReport) {
    let Ok(Some((_, meta))) = crate::build_common::find_ios_pbxproj(search_dir, None) else {
        return;
    };
    if let Some(target) = meta.primary_ios_app_target(None) {
        report.app_name = Some(target.name.clone());
        if let Some(debug) = target
            .configurations
            .get("Debug")
            .or_else(|| target.configurations.values().next())
        {
            report
                .bundle_identifier
                .clone_from(&debug.bundle_identifier);
            report
                .deployment_target
                .clone_from(&debug.deployment_target);
        }
    }
    if report.deployment_target.is_none() {
        report.deployment_target = meta.project_deployment_target;
    }
}

fn populate_nitro_ui_plan(
    project_dir: &Path,
    report: &mut BuildPlanReport,
) -> Result<(), XdevError> {
    let cfg = read_nitro_ui_app_config(project_dir)?;
    let pbx_path = project_dir.join(&cfg.ios.project).join("project.pbxproj");
    if pbx_path.is_file()
        && let Ok(meta) = read_pbxproj(&pbx_path)
    {
        let chosen = meta
            .primary_ios_app_target(Some(&cfg.ios.scheme))
            .or_else(|| meta.primary_ios_app_target(None));
        if let Some(t) = chosen {
            report.app_name = Some(t.name.clone());
            if let Some(d) = t
                .configurations
                .get("Debug")
                .or_else(|| t.configurations.values().next())
            {
                report.bundle_identifier.clone_from(&d.bundle_identifier);
                report.deployment_target.clone_from(&d.deployment_target);
            }
        }
        if report.deployment_target.is_none() {
            report.deployment_target = meta.project_deployment_target;
        }
    }
    if report.app_name.is_none() {
        report.app_name = Some(cfg.name.clone());
    }
    report.nitro_ui = Some(cfg);
    Ok(())
}

fn populate_expo_plan(
    node_bin: &Path,
    project_dir: &Path,
    configuration: BuildConfiguration,
    report: &mut BuildPlanReport,
) -> Result<(), XdevError> {
    let Ok(expo_root) = resolve_pkg(node_bin, project_dir, "expo/package.json") else {
        return Ok(());
    };
    let Ok(al_root) = resolve_pkg(
        node_bin,
        &expo_root,
        "expo-modules-autolinking/package.json",
    ) else {
        return Ok(());
    };
    let al_bin = al_root.join("bin/expo-modules-autolinking.js");
    let flavor = match configuration {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };

    let podfile_props = read_podfile_properties(Some(&project_dir.join("ios")));
    let mut remotes = BTreeSet::new();
    let expo_stdout = capture_node(
        node_bin,
        &[
            &al_bin.to_string_lossy(),
            "resolve",
            "--platform",
            "apple",
            "--json",
        ],
        project_dir,
    )?;
    let expo_manifest = parse_expo_autolinking(&expo_stdout)?;
    for module in &expo_manifest.modules {
        let planned = classify_expo_module(module, flavor, &podfile_props, &mut remotes);
        if planned.strategy == ModuleResolutionStrategy::Pending {
            report.pending_packages.push(planned.package_name.clone());
        }
        report.expo_modules.push(planned);
    }

    let rn_stdout = capture_node(
        node_bin,
        &[
            &al_bin.to_string_lossy(),
            "react-native-config",
            "--platform",
            "ios",
            "--json",
        ],
        project_dir,
    )?;
    let rn_manifest = parse_rn_autolinking(&rn_stdout)?;
    classify_rn_manifest(
        &rn_manifest,
        Some(&al_root),
        &podfile_props,
        &mut remotes,
        report,
    );
    report.remote_packages = remotes.into_iter().collect();
    Ok(())
}

fn populate_bare_rn_plan(
    node_bin: &Path,
    project_dir: &Path,
    report: &mut BuildPlanReport,
) -> Result<(), XdevError> {
    let local_bin = project_dir.join("node_modules/.bin/react-native");
    let raw = if local_bin.is_file() {
        capture_node(&local_bin, &["config"], project_dir)?
    } else if !has_ancestor_node_modules(project_dir) {
        return Ok(());
    } else if let Ok(rn_root) = resolve_pkg(node_bin, project_dir, "react-native/package.json") {
        let cli_js = rn_root.join("cli.js");
        capture_node(
            node_bin,
            &[&cli_js.to_string_lossy(), "config"],
            project_dir,
        )?
    } else {
        return Ok(());
    };
    let manifest = parse_rn_autolinking(&raw)?;
    let podfile_props = read_podfile_properties(Some(&project_dir.join("ios")));
    let mut remotes = BTreeSet::new();
    classify_rn_manifest(&manifest, None, &podfile_props, &mut remotes, report);
    report.remote_packages = remotes.into_iter().collect();
    Ok(())
}

fn classify_rn_manifest(
    manifest: &xdev_core::autolinking::RnAutolinkingManifest,
    al_root: Option<&Path>,
    podfile_props: &BTreeMap<String, String>,
    remotes: &mut BTreeSet<String>,
    report: &mut BuildPlanReport,
) {
    let installed: BTreeSet<String> = manifest.dependencies.keys().cloned().collect();
    for (pkg_name, dep) in &manifest.dependencies {
        if pkg_name == "expo" {
            continue;
        }
        let planned =
            classify_rn_dependency(pkg_name, dep, al_root, &installed, podfile_props, remotes);
        if planned.strategy == ModuleResolutionStrategy::Pending {
            report.pending_packages.push(pkg_name.clone());
        }
        report.rn_libraries.push(planned);
    }
}

fn find_pkg_in_ancestor_node_modules(base_dir: &Path, spec: &str) -> Option<PathBuf> {
    for ancestor in base_dir.ancestors().take(NODE_MODULES_ANCESTOR_DEPTH_MAX) {
        let candidate = ancestor.join("node_modules").join(spec);
        if candidate.is_file()
            && let Some(parent) = candidate.parent()
        {
            return Some(parent.to_path_buf());
        }
    }
    None
}

fn has_ancestor_node_modules(base_dir: &Path) -> bool {
    base_dir
        .ancestors()
        .take(NODE_MODULES_ANCESTOR_DEPTH_MAX)
        .any(|ancestor| ancestor.join("node_modules").is_dir())
}

fn resolve_pkg(node_bin: &Path, base_dir: &Path, spec: &str) -> Result<PathBuf, XdevError> {
    if let Some(found) = find_pkg_in_ancestor_node_modules(base_dir, spec) {
        return Ok(found);
    }
    if !has_ancestor_node_modules(base_dir) {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("no node_modules found for {spec}"),
        ));
    }
    let base_pkg = base_dir.join("package.json");
    let script = format!(
        "const p=require('node:path'); const r=require('node:module').createRequire({:?}); console.log(p.dirname(r.resolve({spec:?})));",
        base_pkg.to_string_lossy()
    );
    let out = capture_node(node_bin, &["-e", &script], base_dir)?;
    Ok(PathBuf::from(String::from_utf8_lossy(&out).trim()))
}

fn capture_node(program: &Path, args: &[&str], cwd: &Path) -> Result<Vec<u8>, XdevError> {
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
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn plans_hermetic_nitro_ui_project_read_only() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"demo","dependencies":{"nitro-ui-cli":"0.1.0"}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("app.json"),
            r#"{"name":"DemoNitro","ios":{"project":"DemoNitro.xcodeproj","scheme":"DemoNitro"}}"#,
        )
        .unwrap();
        let probe = ToolchainProbe {
            host: HostPlatform::Linux,
            swift_bin: None,
            swift_version: None,
            swift_cpp_include: None,
            xtool_bin: None,
            xtool_version: None,
            xtool_meets_floor: false,
            simctl_bin: None,
            darwin_sdk: None,
            ruby_bin: None,
            node_bin: None,
            bun_bin: None,
            usbmuxd_socket: PathBuf::from("/var/run/usbmuxd"),
            usbmuxd_available: false,
            issues: Vec::new(),
        };
        let report = plan_project_build(
            dir.path(),
            BuildConfiguration::Debug,
            HostPlatform::Linux,
            &probe,
            &EnvSnapshot::default(),
        )
        .unwrap();
        assert_eq!(report.project.kind, ProjectKind::NitroUi);
        assert_eq!(report.app_name.as_deref(), Some("DemoNitro"));
        assert_eq!(report.pending_packages, Vec::<String>::new());
        assert!(!dir.path().join(".xdev").exists());

        // plan_project_build uses the exact same default fingerprint context as build runners.
        let expected_ctx = default_fingerprint_context(
            dir.path(),
            ProjectKind::NitroUi,
            BuildConfiguration::Debug,
            &probe,
            &EnvSnapshot::default(),
        );
        let expected_fp = compute_native_fingerprint(dir.path(), &expected_ctx).unwrap();
        assert_eq!(report.fingerprint.sha256, expected_fp.sha256);
    }

    #[cfg(unix)]
    #[test]
    fn plan_skips_node_spawn_when_no_node_modules_exists() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("clean-checkout");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("package.json"),
            r#"{"name":"clean-expo","devEngines":{"runtime":{"name":"node","version":"^24.19.0","onFail":"download"}},"dependencies":{"expo":"57.0.8"}}"#,
        )
        .unwrap();

        let marker = dir.path().join("node-was-spawned");
        let poison_node = dir.path().join("poison-node");
        fs::write(
            &poison_node,
            format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&poison_node, fs::Permissions::from_mode(0o755)).unwrap();

        let probe = ToolchainProbe {
            host: HostPlatform::Linux,
            swift_bin: None,
            swift_version: None,
            swift_cpp_include: None,
            xtool_bin: None,
            xtool_version: None,
            xtool_meets_floor: false,
            simctl_bin: None,
            darwin_sdk: None,
            ruby_bin: None,
            node_bin: Some(poison_node),
            bun_bin: None,
            usbmuxd_socket: PathBuf::from("/var/run/usbmuxd"),
            usbmuxd_available: false,
            issues: Vec::new(),
        };
        let report = plan_project_build(
            &proj,
            BuildConfiguration::Debug,
            HostPlatform::Linux,
            &probe,
            &EnvSnapshot::default(),
        )
        .unwrap();
        assert_eq!(report.project.kind, ProjectKind::Expo);
        assert!(
            !marker.exists(),
            "must not spawn node without node_modules/"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_pkg_finds_hoisted_node_modules_without_spawning_node() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let expo_pkg_dir = dir.path().join("node_modules/expo");
        let mobile_dir = dir.path().join("apps/mobile");
        fs::create_dir_all(&expo_pkg_dir).unwrap();
        fs::create_dir_all(&mobile_dir).unwrap();
        fs::write(expo_pkg_dir.join("package.json"), r#"{"name":"expo"}"#).unwrap();
        fs::write(
            mobile_dir.join("package.json"),
            r#"{"name":"mobile","dependencies":{"expo":"58.0.26"}}"#,
        )
        .unwrap();

        let marker = dir.path().join("node-was-spawned");
        let poison_node = dir.path().join("poison-node");
        fs::write(
            &poison_node,
            format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&poison_node, fs::Permissions::from_mode(0o755)).unwrap();

        let resolved = resolve_pkg(&poison_node, &mobile_dir, "expo/package.json").unwrap();
        assert_eq!(resolved, expo_pkg_dir);
        assert!(
            !marker.exists(),
            "hoisted ancestor node_modules must resolve without spawning node"
        );
    }
}
