//! Read-only SwiftPM Build Graph planner (`xdev plan`).
//!
//! Inspects any Expo, bare React Native, NitroUI, or SwiftPM project without writing to the
//! target repository and emits the full resolved target matrix, strategy breakdown, remote
//! SwiftPM dependencies, and Native Fingerprint cache status.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::autolinking::{parse_expo_autolinking, parse_rn_autolinking};
use xdev_core::detect::detect_project;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    FingerprintContext, NativeBuildCache, NativeFingerprint, compute_native_fingerprint,
};
use xdev_core::model::{BuildConfiguration, HostPlatform, ProjectKind, ProjectSummary};
use xdev_core::pbxproj::read_pbxproj;
use xdev_core::spm_config::read_spm_config;

use crate::bare_rn::has_nitrogen_generated_ios;
use crate::expo_targets::locate_package_root;
use crate::nitro_ui::{NitroUiAppConfig, read_nitro_ui_app_config};
use crate::pod_quirks::{lookup_expo_quirk, lookup_remote_spm_product, lookup_rn_quirk};
use crate::toolchain::{EnvSnapshot, ToolchainProbe};

/// Resolution strategy chosen for an autolinked iOS native package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleResolutionStrategy {
    /// Core Expo bootstrap package (`expo`, `expo-modules-core`, `expo-modules-jsi`).
    CoreBootstrap,
    /// Prebuilt `.xcframework` tarball shipped inside `prebuilds/output/<flavor>/`.
    PrebuiltXcframework,
    /// Upstream `spm.config.json` (in-package or `external-configs/ios/<pkg>/`).
    SpmConfig,
    /// Built-in SwiftPM quirk descriptor (`xdev-runtime::pod_quirks`).
    PodQuirk,
    /// Nitrogen-backed Nitro Module evaluated via Ruby `Pod::Spec` + Swift 6.4 `__OBJC__` guard.
    NitroPodspec,
    /// Legacy CocoaPods-only package evaluated via embedded Ruby `Pod::Spec` stub.
    PodspecFallback,
    /// Native iOS package with no resolvable build manifest.
    Pending,
}

/// Planned resolution details for a single native package.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PlannedModule {
    /// npm package name.
    pub package_name: String,
    /// Primary iOS pod or SwiftPM target name.
    pub pod_name: String,
    /// Strategy selected to integrate this package on Linux.
    pub strategy: ModuleResolutionStrategy,
    /// Whether Nitrogen generated C++/Swift bridge sources were detected.
    pub has_nitrogen: bool,
    /// Extra prebuilt `spm-deps` XCFrameworks bundled beside a prebuilt Expo module.
    pub prebuilt_spm_deps: Vec<String>,
}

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
    let fp_ctx = FingerprintContext {
        kind: project.kind,
        configuration,
        scheme: None,
        metro_port: None,
        packager_host: None,
        bundler_policy: None,
        swift_version: probe.swift_version.clone(),
        darwin_sdk_version: probe.darwin_sdk.as_ref().map(|s| s.sdk_version.clone()),
        xdev_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        xtool_version: probe.xtool_version.clone(),
        excluded_modules: Vec::new(),
        extra_native_dirs: Vec::new(),
    };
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
    };

    match report.project.kind {
        ProjectKind::Expo => {
            populate_pbx_metadata(&project_dir.join("ios"), &mut report);
            if let Some(node) = probe.node_bin.as_deref() {
                populate_expo_plan(node, project_dir, configuration, &mut report)?;
            }
        }
        ProjectKind::BareReactNative => {
            populate_pbx_metadata(&project_dir.join("ios"), &mut report);
            if let Some(node) = probe.node_bin.as_deref() {
                populate_bare_rn_plan(node, project_dir, &mut report)?;
            }
        }
        ProjectKind::NitroUi => {
            populate_nitro_ui_plan(project_dir, &mut report)?;
        }
        ProjectKind::SwiftPackage => {}
    }

    Ok(report)
}

fn populate_pbx_metadata(search_dir: &Path, report: &mut BuildPlanReport) {
    let Ok(entries) = fs::read_dir(search_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let pbx = entry.path().join("project.pbxproj");
        if pbx.is_file()
            && let Ok(meta) = read_pbxproj(&pbx)
        {
            if let Some(target) = meta.app_targets.first() {
                report.app_name = Some(target.name.clone());
                if let Some(debug) = target.configurations.get("Debug") {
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
            return;
        }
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
            .app_targets
            .iter()
            .find(|t| t.name == cfg.ios.scheme)
            .or_else(|| meta.app_targets.first());
        if let Some(t) = chosen {
            report.app_name = Some(t.name.clone());
            if let Some(d) = t.configurations.get("Debug") {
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
        let planned = classify_expo_module(module, flavor, &mut remotes);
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
    classify_rn_manifest(&rn_manifest, Some(&al_root), &mut remotes, report);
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
    let mut remotes = BTreeSet::new();
    classify_rn_manifest(&manifest, None, &mut remotes, report);
    report.remote_packages = remotes.into_iter().collect();
    Ok(())
}

fn planned_entry(
    package_name: &str,
    pod_name: &str,
    strategy: ModuleResolutionStrategy,
    has_nitrogen: bool,
    prebuilt_spm_deps: Vec<String>,
) -> PlannedModule {
    PlannedModule {
        package_name: package_name.to_owned(),
        pod_name: pod_name.to_owned(),
        strategy,
        has_nitrogen,
        prebuilt_spm_deps,
    }
}

fn classify_expo_module(
    module: &xdev_core::autolinking::ExpoModuleEntry,
    flavor: &str,
    remotes: &mut BTreeSet<String>,
) -> PlannedModule {
    let pod_name = module
        .pods
        .first()
        .map_or_else(|| module.package_name.clone(), |p| p.pod_name.clone());
    if matches!(
        module.package_name.as_str(),
        "expo" | "expo-modules-core" | "expo-modules-jsi"
    ) {
        return planned_entry(
            &module.package_name,
            &pod_name,
            ModuleResolutionStrategy::CoreBootstrap,
            false,
            Vec::new(),
        );
    }
    let Some(pod) = module.pods.first() else {
        return planned_entry(
            &module.package_name,
            &pod_name,
            ModuleResolutionStrategy::Pending,
            false,
            Vec::new(),
        );
    };
    let Some(pkg_root) = locate_package_root(&pod.podspec_dir) else {
        return planned_entry(
            &module.package_name,
            &pod_name,
            ModuleResolutionStrategy::Pending,
            false,
            Vec::new(),
        );
    };
    resolve_expo_strategy(
        &module.package_name,
        &pod_name,
        &pod.podspec_dir,
        &pkg_root,
        flavor,
        remotes,
    )
}

fn resolve_expo_strategy(
    pkg_name: &str,
    pod_name: &str,
    podspec_dir: &Path,
    pkg_root: &Path,
    flavor: &str,
    remotes: &mut BTreeSet<String>,
) -> PlannedModule {
    let prebuilt = pkg_root
        .join("prebuilds/output")
        .join(flavor)
        .join("xcframeworks")
        .join(format!("{pod_name}.tar.gz"));
    if prebuilt.is_file() {
        return planned_entry(
            pkg_name,
            pod_name,
            ModuleResolutionStrategy::PrebuiltXcframework,
            false,
            list_prebuilt_spm_deps(pkg_root, flavor),
        );
    }
    let spm_path = pkg_root.join("spm.config.json");
    if spm_path.is_file()
        && let Ok(cfg) = read_spm_config(&spm_path)
        && cfg.products.iter().any(|p| p.name == pod_name)
    {
        return planned_entry(
            pkg_name,
            pod_name,
            ModuleResolutionStrategy::SpmConfig,
            false,
            Vec::new(),
        );
    }
    if let Some(quirk) = lookup_expo_quirk(pkg_name, pod_name, pkg_root) {
        collect_product_remotes(&quirk, remotes);
        return planned_entry(
            pkg_name,
            pod_name,
            ModuleResolutionStrategy::PodQuirk,
            false,
            Vec::new(),
        );
    }
    let podspec = podspec_dir.join(format!("{pod_name}.podspec"));
    let strategy = if podspec.is_file() {
        ModuleResolutionStrategy::PodspecFallback
    } else {
        ModuleResolutionStrategy::Pending
    };
    planned_entry(
        pkg_name,
        pod_name,
        strategy,
        has_nitrogen_generated_ios(pkg_root),
        Vec::new(),
    )
}

fn classify_rn_manifest(
    manifest: &xdev_core::autolinking::RnAutolinkingManifest,
    al_root: Option<&Path>,
    remotes: &mut BTreeSet<String>,
    report: &mut BuildPlanReport,
) {
    for (pkg_name, dep) in &manifest.dependencies {
        if pkg_name == "expo" {
            continue;
        }
        let has_nitro = has_nitrogen_generated_ios(&dep.root);
        let pod_name = dep
            .platforms
            .ios
            .as_ref()
            .and_then(|ios| ios.podspec_path.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or(pkg_name)
            .to_owned();

        let ext_spm = al_root.map(|r| {
            r.join("external-configs/ios")
                .join(pkg_name)
                .join("spm.config.json")
        });
        let local_spm = dep.root.join("spm.config.json");
        let chosen_spm = ext_spm
            .filter(|p| p.is_file())
            .or_else(|| local_spm.is_file().then_some(local_spm));

        let strategy = if chosen_spm.is_some() {
            ModuleResolutionStrategy::SpmConfig
        } else if let Some(quirk) = lookup_rn_quirk(pkg_name, &dep.root) {
            collect_product_remotes(&quirk, remotes);
            ModuleResolutionStrategy::PodQuirk
        } else if dep
            .platforms
            .ios
            .as_ref()
            .is_some_and(|ios| ios.podspec_path.is_file())
        {
            if has_nitro {
                ModuleResolutionStrategy::NitroPodspec
            } else {
                ModuleResolutionStrategy::PodspecFallback
            }
        } else {
            ModuleResolutionStrategy::Pending
        };

        if strategy == ModuleResolutionStrategy::Pending {
            report.pending_packages.push(pkg_name.clone());
        }
        report.rn_libraries.push(PlannedModule {
            package_name: pkg_name.clone(),
            pod_name,
            strategy,
            has_nitrogen: has_nitro,
            prebuilt_spm_deps: Vec::new(),
        });
    }
}

fn collect_product_remotes(
    product: &xdev_core::spm_config::SpmProduct,
    remotes: &mut BTreeSet<String>,
) {
    for target in &product.targets {
        for prod in &target.products {
            if let Some(remote) = lookup_remote_spm_product(prod) {
                remotes.insert(remote.package_clause.to_owned());
            }
        }
    }
}

fn list_prebuilt_spm_deps(pkg_root: &Path, flavor: &str) -> Vec<String> {
    let mut deps = Vec::new();
    let dir = pkg_root.join("prebuilds/spm-deps");
    let Ok(entries) = fs::read_dir(&dir) else {
        return deps;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry
            .path()
            .join(flavor)
            .join(format!("{name}.xcframework/Info.plist"))
            .is_file()
        {
            deps.push(name);
        }
    }
    deps.sort();
    deps
}

fn resolve_pkg(node_bin: &Path, base_dir: &Path, spec: &str) -> Result<PathBuf, XdevError> {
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
    }
}
