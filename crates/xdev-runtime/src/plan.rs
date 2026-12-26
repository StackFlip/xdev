//! Read-only SwiftPM Build Graph planner (`xdev plan`).
//!
//! Inspects any Expo, bare React Native, NitroUI, or SwiftPM project without writing to the
//! target repository and emits the full resolved target matrix, strategy breakdown, remote
//! SwiftPM dependencies, and Native Fingerprint cache status.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use xdev_core::autolinking::{
    ExpoAutolinkingManifest, RnAutolinkingManifest, parse_expo_autolinking, parse_rn_autolinking,
};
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

use crate::build_common::{
    capture_checked_cmd, default_fingerprint_context, has_ancestor_node_modules,
    resolve_node_package_root,
};

pub use crate::expo_targets::{ModuleResolutionStrategy, PlannedModule};
use crate::expo_targets::{
    classify_expo_module, classify_rn_dependency, deduplicate_remote_package_clauses,
    read_podfile_properties,
};
use crate::nitro_ui::{NitroUiAppConfig, read_nitro_ui_app_config};
use crate::toolchain::{EnvSnapshot, ToolchainProbe};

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
    let build_dir = crate::build_common::resolve_build_root(project_dir, env);
    let cache_path = build_dir.join("fingerprint-cache.json");
    let cache_hit = configuration == BuildConfiguration::Debug
        && NativeBuildCache::load_or_empty(&cache_path)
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
        if let Some(settings) = target.settings(report.fingerprint.configuration) {
            report
                .bundle_identifier
                .clone_from(&settings.bundle_identifier);
            report
                .deployment_target
                .clone_from(&settings.deployment_target);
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
            .primary_ios_app_target(Some(cfg.ios.target.as_deref().unwrap_or(&cfg.ios.scheme)))
            .or_else(|| meta.primary_ios_app_target(None));
        if let Some(t) = chosen {
            report.app_name = Some(t.name.clone());
            if let Some(d) = t.settings(report.fingerprint.configuration) {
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
    let Ok(expo_root) = resolve_node_package_root(node_bin, project_dir, "expo/package.json")
    else {
        return Ok(());
    };
    let Ok(al_root) = resolve_node_package_root(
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
    let (expo_manifest, rn_manifest) = resolve_plan_manifests(node_bin, &al_bin, project_dir)?;
    let expo_packages: BTreeSet<String> = expo_manifest
        .modules
        .iter()
        .map(|module| module.package_name.clone())
        .collect();
    for module in &expo_manifest.modules {
        let planned = classify_expo_module(module, flavor, &podfile_props, &mut remotes);
        if planned.strategy == ModuleResolutionStrategy::Pending {
            report.pending_packages.push(planned.package_name.clone());
        }
        report.expo_modules.push(planned);
    }

    classify_rn_manifest(
        &rn_manifest,
        Some(&al_root),
        &expo_packages,
        &podfile_props,
        &mut remotes,
        report,
    );
    report.remote_packages = deduplicate_remote_package_clauses(&remotes);
    Ok(())
}

fn resolve_plan_manifests(
    node_bin: &Path,
    al_bin: &Path,
    project_dir: &Path,
) -> Result<(ExpoAutolinkingManifest, RnAutolinkingManifest), XdevError> {
    let al_bin = al_bin.to_string_lossy();
    let capture = |command: &str, platform: &str| {
        capture_checked_cmd(
            node_bin,
            &[&al_bin, command, "--platform", platform, "--json"],
            project_dir,
        )
    };
    std::thread::scope(|scope| {
        let rn = scope.spawn(|| capture("react-native-config", "ios"));
        // Keep resolve errors (including malformed JSON) ahead of React Native errors.
        let expo = parse_expo_autolinking(&capture("resolve", "apple")?)?;
        let rn_stdout = rn.join().map_err(|_| {
            XdevError::new(
                ErrorCode::IoError,
                "react-native autolinking thread panicked",
            )
        })??;
        Ok((expo, parse_rn_autolinking(&rn_stdout)?))
    })
}

fn populate_bare_rn_plan(
    node_bin: &Path,
    project_dir: &Path,
    report: &mut BuildPlanReport,
) -> Result<(), XdevError> {
    let local_bin = project_dir.join("node_modules/.bin/react-native");
    let raw = if local_bin.is_file() {
        capture_checked_cmd(&local_bin, &["config"], project_dir)?
    } else if !has_ancestor_node_modules(project_dir) {
        return Ok(());
    } else if let Ok(rn_root) =
        resolve_node_package_root(node_bin, project_dir, "react-native/package.json")
    {
        let cli_js = rn_root.join("cli.js");
        capture_checked_cmd(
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
    let empty_skip = BTreeSet::new();
    classify_rn_manifest(
        &manifest,
        None,
        &empty_skip,
        &podfile_props,
        &mut remotes,
        report,
    );
    report.remote_packages = deduplicate_remote_package_clauses(&remotes);
    Ok(())
}

fn classify_rn_manifest(
    manifest: &RnAutolinkingManifest,
    al_root: Option<&Path>,
    skip_packages: &BTreeSet<String>,
    podfile_props: &BTreeMap<String, String>,
    remotes: &mut BTreeSet<String>,
    report: &mut BuildPlanReport,
) {
    let installed: BTreeSet<String> = manifest.dependencies.keys().cloned().collect();
    for (pkg_name, dep) in &manifest.dependencies {
        if pkg_name == "expo" || skip_packages.contains(pkg_name) {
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn plan_runs_both_commands_and_prefers_resolve_errors() {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("autolink.sh");
        fs::write(
            &script,
            r#"case "$1" in
            resolve) cat resolve.json ;;
            react-native-config) touch rn-started; echo rn-failed >&2; exit 1 ;;
        esac"#,
        )
        .unwrap();
        let run = || resolve_plan_manifests(Path::new("/bin/sh"), &script, dir.path()).unwrap_err();
        assert!(run().message().contains("resolve.json"));
        assert!(dir.path().join("rn-started").is_file());
        fs::remove_file(dir.path().join("rn-started")).unwrap();
        fs::write(dir.path().join("resolve.json"), "invalid").unwrap();
        assert_eq!(run().code(), ErrorCode::InvalidManifest);
        assert!(dir.path().join("rn-started").is_file());
        fs::write(dir.path().join("resolve.json"), r#"{"modules":[]}"#).unwrap();
        assert!(run().message().contains("rn-failed"));
    }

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

        let resolved =
            resolve_node_package_root(&poison_node, &mobile_dir, "expo/package.json").unwrap();
        assert_eq!(resolved, fs::canonicalize(&expo_pkg_dir).unwrap());
        assert!(
            !marker.exists(),
            "hoisted ancestor node_modules must resolve without spawning node"
        );
    }

    fn make_rn_dep_map(proj: &Path, media_dir: &Path, rn_dir: &Path) -> RnAutolinkingManifest {
        fs::create_dir_all(media_dir.join("ios")).unwrap();
        fs::create_dir_all(rn_dir).unwrap();
        fs::write(
            proj.join("package.json"),
            r#"{"name":"demo","dependencies":{"expo":"58.0.0"}}"#,
        )
        .unwrap();
        fs::write(
            media_dir.join("spm.config.json"),
            r#"{"products":[{"name":"ExpoMediaLibrary","targets":[]}]}"#,
        )
        .unwrap();
        fs::write(
            rn_dir.join("spm.config.json"),
            r#"{"products":[{"name":"RNSVG","targets":[]}]}"#,
        )
        .unwrap();
        let mut deps = BTreeMap::new();
        for (name, root, podspec) in [
            (
                "expo-media-library",
                media_dir.to_path_buf(),
                media_dir.join("ios/ExpoMediaLibrary.podspec"),
            ),
            (
                "react-native-svg",
                rn_dir.to_path_buf(),
                rn_dir.join("RNSVG.podspec"),
            ),
        ] {
            deps.insert(
                name.to_owned(),
                xdev_core::autolinking::RnDependencyEntry {
                    root,
                    name: Some(name.to_owned()),
                    platforms: xdev_core::autolinking::RnDependencyPlatforms {
                        ios: Some(xdev_core::autolinking::RnIosPlatformConfig {
                            podspec_path: podspec,
                            version: Some("1.0.0".to_owned()),
                        }),
                    },
                },
            );
        }
        RnAutolinkingManifest { dependencies: deps }
    }

    #[test]
    fn classify_rn_manifest_skips_expo_managed_packages() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("demo");
        let media_dir = proj.join("packages/expo-media-library");
        let rn_dir = proj.join("node_modules/react-native-svg");
        let manifest = make_rn_dep_map(&proj, &media_dir, &rn_dir);
        let env = EnvSnapshot {
            usbmuxd_socket_address: Some(
                dir.path()
                    .join("absent.sock")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..EnvSnapshot::default()
        };
        let probe = crate::toolchain::probe_toolchain(HostPlatform::Linux, &env);
        let mut report = plan_project_build(
            &proj,
            BuildConfiguration::Debug,
            HostPlatform::Linux,
            &probe,
            &env,
        )
        .unwrap();
        let skip = BTreeSet::from(["expo-media-library".to_owned()]);
        let mut remotes = BTreeSet::new();
        classify_rn_manifest(
            &manifest,
            None,
            &skip,
            &BTreeMap::new(),
            &mut remotes,
            &mut report,
        );
        let rn_names: Vec<&str> = report
            .rn_libraries
            .iter()
            .map(|m| m.package_name.as_str())
            .collect();
        assert_eq!(rn_names, vec!["react-native-svg"]);
    }
}
