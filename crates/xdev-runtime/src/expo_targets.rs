//! Expo and React Native SwiftPM target generation strictly inside [`SafeOutputRoot`] (ADR-002).
//!
//! Consumes Expo `prebuilds/` + `prebuilds/spm-deps/` first, then `spm.config.json` (in-package or
//! `expo-modules-autolinking/external-configs/ios/`), then minimal built-in pod quirks, and falls
//! back to the embedded Ruby `Pod::Spec` JSON stub for all remaining CocoaPods-only libraries.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

use xdev_core::autolinking::{
    ExpoAutolinkingManifest, ExpoModuleEntry, RnAutolinkingManifest, RnDependencyEntry,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::glob::matches_glob;
use xdev_core::model::BuildConfiguration;
use xdev_core::overlay::{
    ReactHeaderBridge, ReactHeaderLayout, SafeOutputRoot, StagingDir,
    is_swift_importable_objc_header, relative_path, write_swift_interop_headers,
};
use xdev_core::plist_util::build_bundle_info_plist;
use xdev_core::podspec::{
    DerivedPodTarget, DerivedTargetKind, PodSpec, PodspecResolveContext, PodspecResolver,
    PodspecSpmDependency, PodspecSpmRequirement, active_subspecs as core_active_subspecs,
    is_isolated_objc_subspec, matches_podspec_exclude, plan_targets_from_podspec,
};
use xdev_core::spm_config::{
    PackageSwiftTargetLayout, SPM_CONFIG_BYTES_MAX, SpmFileMapping, SpmManifestPatch,
    SpmPackageDep, SpmProduct, SpmResource, SpmTarget, apply_spm_manifest_patches,
    read_package_swift_layouts, read_spm_config, resolve_compiler_flags,
    rewrite_patched_manifest_local_deps,
};

use crate::artifacts::extract_tar_gz_safely;
use crate::bare_rn::{has_nitrogen_generated_ios, is_nitrogen_registration_source};
use crate::build_common::find_pkg_in_ancestor_node_modules;
use crate::pod_quirks::{
    lookup_expo_quirk, lookup_remote_spm_product, lookup_rn_quirk_with_packages,
};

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
    /// Nitrogen-backed Nitro Module evaluated via 4-tier podspec + Swift 6.4 `__OBJC__` guard.
    NitroPodspec,
    /// CocoaPods-only package resolved via 4-tier podspec pipeline.
    PodspecFallback,
    /// Native iOS package with no resolvable build manifest.
    Pending,
}

/// Planned resolution details for a single native package shared by `xdev plan` and builds.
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

/// Directories skipped while scanning installed native package source trees.
const SKIPPED_WALK_DIRS: [&str; 6] = [
    "node_modules",
    "android",
    "example",
    "Tests",
    "__tests__",
    "fixtures",
];

/// Maximum files scanned inside a single native package directory.
const PACKAGE_FILES_MAX: usize = 16_384;

/// Core XCFramework paths shared across all SwiftPM compilation targets.
#[derive(Debug, Clone)]
pub struct CoreFrameworkPaths {
    /// `React.xcframework` path.
    pub react: PathBuf,
    /// `ReactNativeDependencies.xcframework` path.
    pub react_dependencies: PathBuf,
    /// `hermesvm.xcframework` or `hermes.xcframework` path.
    pub hermes: PathBuf,
    /// Optional compiled `ExpoModulesJSI.xcframework` path.
    pub expo_jsi: Option<PathBuf>,
    /// Optional prebuilt `ExpoModulesCore.xcframework` path.
    pub expo_core: Option<PathBuf>,
    /// Optional prebuilt `ExpoModulesWorklets.xcframework` path.
    pub expo_worklets: Option<PathBuf>,
}

impl CoreFrameworkPaths {
    /// Returns the XCFramework/module target name for Hermes (`"hermes"` for V0, `"hermesvm"` for V1).
    #[must_use]
    pub fn hermes_target_name(&self) -> &'static str {
        if self.hermes.file_name().and_then(|name| name.to_str()) == Some("hermes.xcframework") {
            "hermes"
        } else {
            "hermesvm"
        }
    }
}

/// CocoaPods `s.resource_bundles` entry discovered during target generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodResourceBundle {
    /// Bundle name without `.bundle` suffix (for example `"T3NativeControlIcons"`).
    pub bundle_name: String,
    /// Absolute source file paths matched inside the pod package.
    pub files: Vec<PathBuf>,
}

/// Accumulated SwiftPM graph fragments produced by target generators.
#[derive(Debug, Clone, Default)]
pub struct GeneratedTargetSet {
    /// SwiftPM `.target(...)` declaration snippets.
    pub targets: Vec<String>,
    /// Target/framework names to attach to the final iOS app target.
    pub app_dependencies: Vec<String>,
    /// Additional `.binaryTarget(name, path)` entries discovered (e.g. `ExpoImage` + `SDWebImage`).
    pub binary_targets: BTreeMap<String, PathBuf>,
    /// Remote `.package(...)` clauses required by pod dependencies (e.g. `Reachability.swift`).
    pub remote_packages: BTreeSet<String>,
    /// Extra Swift flags required by the app target.
    pub app_swift_flags: Vec<String>,
    /// Extra linker flags required by the app target (for example `-Xlinker -force_load -Xlinker <path>`).
    pub app_linker_flags: Vec<String>,
    /// Packages skipped or lacking native iOS targets.
    pub pending_packages: Vec<String>,
    /// References that another module may satisfy once all targets have been collected.
    pending_pods: BTreeSet<PodRequirement>,
    /// CocoaPods `s.resource_bundles` staged into `<App>/Resources/<Bundle>.bundle`.
    pub pod_resource_bundles: Vec<PodResourceBundle>,
    /// Bridge `-Xcc` flags emitted by Swift targets, keyed by Swift target name, for transitive propagation.
    pub swift_bridge_flags: BTreeMap<String, Vec<String>>,
    /// Direct local SwiftPM dependency names for each emitted Swift target, keyed by Swift target name.
    pub swift_target_deps: BTreeMap<String, Vec<String>>,
}

/// A remote binary shared by several modules must be declared once per package.
pub(crate) fn extend_targets(targets: &mut Vec<String>, more: Vec<String>) {
    for target in more {
        if !target.starts_with(".binaryTarget(") || !targets.contains(&target) {
            targets.push(target);
        }
    }
}

impl GeneratedTargetSet {
    pub(crate) fn merge(&mut self, part: Self) {
        extend_targets(&mut self.targets, part.targets);
        self.app_dependencies.extend(part.app_dependencies);
        self.binary_targets.extend(part.binary_targets);
        self.remote_packages.extend(part.remote_packages);
        self.app_swift_flags.extend(part.app_swift_flags);
        self.app_linker_flags.extend(part.app_linker_flags);
        self.pending_packages.extend(part.pending_packages);
        self.pending_pods.extend(part.pending_pods);
        self.pod_resource_bundles.extend(part.pod_resource_bundles);
        self.swift_bridge_flags.extend(part.swift_bridge_flags);
        self.swift_target_deps.extend(part.swift_target_deps);
    }

    /// Check after merging so that source targets and vendored binaries can appear in any order.
    pub(crate) fn check_pod_dependencies(&self, ctx: &BuildContext<'_>) -> Result<(), XdevError> {
        if self.pending_pods.is_empty() {
            return Ok(());
        }
        let mut provided: BTreeSet<_> = core_framework_names(ctx.core_frameworks)
            .into_iter()
            .collect();
        provided.extend(self.binary_targets.keys().cloned());
        provided.extend(self.app_dependencies.iter().cloned());
        provided.extend(
            self.targets
                .iter()
                .filter_map(|target| extract_target_name(target)),
        );
        if ctx.core_frameworks.expo_worklets.is_some() {
            provided.insert("ExpoModulesWorklets".to_owned());
        }
        let missing = self.pending_pods.iter().filter(|dep| {
            let base = dep.name.split('/').next().unwrap_or(&dep.name).trim();
            !provided.contains(base)
        });
        check_missing_pods(missing)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PodRequirement {
    owner: String,
    name: String,
    requirements: Vec<String>,
}

impl PodRequirement {
    pub(crate) fn new(owner: &str, name: &str, requirements: &[String]) -> Self {
        Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
            requirements: requirements.to_vec(),
        }
    }

    fn description(&self) -> String {
        const DETAIL_CHARS_MAX: usize = 240;
        // Only render version constraints, never arbitrary podspec options or source URLs.
        let versions = self
            .requirements
            .iter()
            .filter(|v| {
                !v.is_empty()
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" .~<>=,!+-".contains(&b))
            })
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let text = if versions.is_empty() {
            format!("{} requires {}", self.owner, self.name)
        } else {
            format!("{} requires {} ({versions})", self.owner, self.name)
        };
        text.chars()
            .filter(|c| !c.is_control())
            .take(DETAIL_CHARS_MAX)
            .collect()
    }
}

pub(crate) fn check_missing_pods<'a>(
    mut missing: impl Iterator<Item = &'a PodRequirement>,
) -> Result<(), XdevError> {
    const MAX_SHOWN: usize = 10;
    let mut details = missing
        .by_ref()
        .take(MAX_SHOWN)
        .map(PodRequirement::description)
        .collect::<Vec<_>>();
    if details.is_empty() {
        return Ok(());
    }
    let remaining = missing.count();
    if remaining != 0 {
        details.push(format!("and {remaining} more"));
    }
    Err(XdevError::new(
        ErrorCode::UnresolvedNativeDependency,
        format!("Unresolved iOS dependencies:\n  {}", details.join("\n  ")),
    )
    .with_hint(
        "Check that the required native module is installed and autolinked for iOS.\n\
         Map a SwiftPM package (git, version and optional product) or a binary XCFramework \
         (HTTPS ZIP url and SHA-256 checksum) with `apple.extraPods` in `ios/Podfile.properties.json`.",
    ))
}

/// Shared paths and flags passed into target generators.
#[derive(Debug, Clone)]
pub struct BuildContext<'a> {
    /// Application project root directory (`project_dir`) holding `.xdev/podspecs.lock.json`.
    pub project_dir: &'a Path,
    /// Safe canonical build root for the app SwiftPM package (`.xdev/build/app`).
    pub app_root: &'a SafeOutputRoot,
    /// Shared frameworks extraction root (`.xdev/build/frameworks`).
    pub frameworks_root: &'a Path,
    /// Generated codegen root (`.xdev/build/codegen/build/generated/ios`).
    pub codegen_ios_dir: &'a Path,
    /// Prepared React header bridge (VFS + modulemap + forwarding headers).
    pub header_bridge: &'a ReactHeaderBridge,
    /// All header-containing subdirectories inside `header_bridge.react_headers_dir`.
    pub react_header_subdirs: &'a [PathBuf],
    /// Core XCFramework paths.
    pub core_frameworks: &'a CoreFrameworkPaths,
    /// Swift C++ bridging include directory (`<swift>/include`).
    pub swift_cpp_include: &'a Path,
    /// Optional Expo SDK 58+ Linux `@ExpoModule` macro plugin flags.
    pub macro_plugin_flags: &'a [String],
    /// React Native minor version string (for example `"88"`).
    pub rn_minor: &'a str,
    /// Debug vs Release configuration.
    pub configuration: BuildConfiguration,
    /// Optional project `ios/` directory (passed to Ruby `Pod::Spec` stub).
    pub project_ios_dir: Option<&'a Path>,
    /// Optional explicit system `ruby` binary for Tier-4 dynamic podspec evaluation.
    pub ruby_bin: Option<&'a Path>,
    /// `SwiftBuild` platform directory suffix (`iphoneos` or `iphonesimulator`).
    pub platform_dir_suffix: &'a str,
    /// Set of installed RN package names (for optional cross-pod deps like `react-native-worklets`).
    pub installed_rn_packages: &'a BTreeSet<String>,
    /// Set of installed/autolinked CocoaPods pod names (for `autolinkWhen.podName` gates).
    pub installed_pod_names: &'a BTreeSet<String>,
    /// Pod-name to SwiftPM public target-name aliases when `s.module_name` or `s.header_dir` renames targets.
    pub pod_target_aliases: &'a BTreeMap<String, Vec<String>>,
    /// Optional active Darwin iOS SDK version string (for example `"27.0"`).
    pub darwin_sdk_version: Option<&'a str>,
}

/// Define that every C, Objective-C, and C++ file of a release build needs.
///
/// React Native's headers give its C++ classes debug members without it, which its release
/// framework does not have.
pub(crate) const RELEASE_DEFINE: &str = "-DNDEBUG=1";

/// The same define for the headers that Swift files import, when `configuration` needs it.
pub(crate) fn release_swift_flags(
    configuration: BuildConfiguration,
) -> impl Iterator<Item = String> {
    let flags = (configuration == BuildConfiguration::Release).then_some(["-Xcc", RELEASE_DEFINE]);
    flags.into_iter().flatten().map(str::to_owned)
}

/// Reads `<ios>/Podfile.properties.json` into string key/value switches for `autolinkWhen`.
#[must_use]
pub fn read_podfile_properties(project_ios_dir: Option<&Path>) -> BTreeMap<String, String> {
    let Some(ios_dir) = project_ios_dir else {
        return BTreeMap::new();
    };
    let path = ios_dir.join("Podfile.properties.json");
    let Ok(bytes) = fs::read(&path) else {
        return BTreeMap::new();
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(&bytes)
    else {
        return BTreeMap::new();
    };
    let mut props = BTreeMap::new();
    for (k, v) in map {
        let s = match v {
            serde_json::Value::String(text) => text,
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        props.insert(k, s);
    }
    props
}

/// Unified Expo module strategy classification consumed by both `xdev plan` and target builders.
#[must_use]
pub fn classify_expo_module(
    module: &ExpoModuleEntry,
    flavor: &str,
    podfile_props: &BTreeMap<String, String>,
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
        return planned_module(
            &module.package_name,
            &pod_name,
            ModuleResolutionStrategy::CoreBootstrap,
            false,
            Vec::new(),
        );
    }
    let Some(pod) = module.pods.first() else {
        return planned_module(
            &module.package_name,
            &pod_name,
            ModuleResolutionStrategy::Pending,
            false,
            Vec::new(),
        );
    };
    let Some(pkg_root) = locate_package_root(&pod.podspec_dir) else {
        return planned_module(
            &module.package_name,
            &pod_name,
            ModuleResolutionStrategy::Pending,
            false,
            Vec::new(),
        );
    };
    classify_expo_with_root(
        &module.package_name,
        &pod_name,
        &pod.podspec_dir,
        &pkg_root,
        flavor,
        podfile_props,
        remotes,
    )
}

fn classify_expo_with_root(
    pkg_name: &str,
    pod_name: &str,
    podspec_dir: &Path,
    pkg_root: &Path,
    flavor: &str,
    podfile_props: &BTreeMap<String, String>,
    remotes: &mut BTreeSet<String>,
) -> PlannedModule {
    let prebuilt = pkg_root
        .join("prebuilds/output")
        .join(flavor)
        .join("xcframeworks")
        .join(format!("{pod_name}.tar.gz"));
    if prebuilt.is_file() {
        return planned_module(
            pkg_name,
            pod_name,
            ModuleResolutionStrategy::PrebuiltXcframework,
            false,
            list_prebuilt_spm_deps(pkg_root, flavor),
        );
    }
    if let Ok(Some((prod, _))) = load_expo_spm_or_quirk(pkg_name, pod_name, pkg_root) {
        collect_product_remotes(&prod, podfile_props, remotes);
        let is_spm = pkg_root.join("spm.config.json").is_file()
            && read_spm_config(&pkg_root.join("spm.config.json"))
                .is_ok_and(|c| c.products.iter().any(|p| p.name == pod_name));
        let strategy = if is_spm {
            ModuleResolutionStrategy::SpmConfig
        } else {
            ModuleResolutionStrategy::PodQuirk
        };
        return planned_module(pkg_name, pod_name, strategy, false, Vec::new());
    }
    let podspec = podspec_dir.join(format!("{pod_name}.podspec"));
    let podspec_json = podspec_dir.join(format!("{pod_name}.podspec.json"));
    let strategy = if podspec.is_file() || podspec_json.is_file() {
        ModuleResolutionStrategy::PodspecFallback
    } else {
        ModuleResolutionStrategy::Pending
    };
    planned_module(
        pkg_name,
        pod_name,
        strategy,
        has_nitrogen_generated_ios(pkg_root),
        Vec::new(),
    )
}

/// Unified React Native library strategy classification consumed by both `xdev plan` and builders.
#[must_use]
pub fn classify_rn_dependency(
    pkg_name: &str,
    dep: &RnDependencyEntry,
    al_root: Option<&Path>,
    installed_packages: &BTreeSet<String>,
    podfile_props: &BTreeMap<String, String>,
    remotes: &mut BTreeSet<String>,
) -> PlannedModule {
    let has_nitro = has_nitrogen_generated_ios(&dep.root);
    let pod_name = dep
        .platforms
        .ios
        .as_ref()
        .and_then(|ios| ios.podspec_path.file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or(pkg_name)
        .to_owned();
    if let Ok(Some((prod, _))) =
        load_rn_spm_or_quirk(pkg_name, &dep.root, al_root, installed_packages)
    {
        collect_product_remotes(&prod, podfile_props, remotes);
        let strategy = if has_spm_config_for_rn(pkg_name, &dep.root, al_root) {
            ModuleResolutionStrategy::SpmConfig
        } else {
            ModuleResolutionStrategy::PodQuirk
        };
        return planned_module(pkg_name, &pod_name, strategy, has_nitro, Vec::new());
    }
    let has_podspec = dep
        .platforms
        .ios
        .as_ref()
        .is_some_and(|ios| ios.podspec_path.is_file());
    let strategy = if has_podspec {
        if has_nitro {
            ModuleResolutionStrategy::NitroPodspec
        } else {
            ModuleResolutionStrategy::PodspecFallback
        }
    } else {
        ModuleResolutionStrategy::Pending
    };
    planned_module(pkg_name, &pod_name, strategy, has_nitro, Vec::new())
}

fn planned_module(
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

fn has_spm_config_for_rn(pkg_name: &str, pkg_root: &Path, al_root: Option<&Path>) -> bool {
    let ext = al_root.is_some_and(|r| {
        r.join("external-configs/ios")
            .join(pkg_name)
            .join("spm.config.json")
            .is_file()
    });
    ext || pkg_root.join("spm.config.json").is_file()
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

fn collect_product_remotes(
    product: &SpmProduct,
    podfile_props: &BTreeMap<String, String>,
    remotes: &mut BTreeSet<String>,
) {
    if let Some(when) = &product.autolink_when
        && !when.is_enabled(podfile_props).unwrap_or(false)
    {
        return;
    }
    let mut disabled_products = BTreeSet::new();
    for pkg in &product.spm_packages {
        let enabled = pkg
            .autolink_when
            .as_ref()
            .is_none_or(|w| w.is_enabled(podfile_props).unwrap_or(false));
        if enabled {
            remotes.insert(render_spm_package_clause(pkg));
        } else {
            disabled_products.insert(pkg.product_name.as_str());
        }
    }
    for target in &product.targets {
        for prod in &target.products {
            if disabled_products.contains(prod.as_str()) {
                continue;
            }
            if let Some(remote) = lookup_remote_spm_product(prod) {
                remotes.insert(remote.package_clause.to_owned());
            }
        }
    }
}

const PATCHED_SPM_STAMP_FILE: &str = ".xdev-patched-stamp";

fn spm_package_identity(pkg: &SpmPackageDep) -> String {
    pkg.package_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(|| spm_package_slug(&pkg.url), str::to_owned)
}

fn render_spm_package_clause(pkg: &SpmPackageDep) -> String {
    if let Some(exact) = pkg.effective_exact() {
        format!(".package(url: {:?}, exact: {exact:?})", pkg.url)
    } else if let Some(from) = pkg.effective_from() {
        format!(".package(url: {:?}, from: {from:?})", pkg.url)
    } else if let Some(revision) = pkg.effective_revision() {
        format!(".package(url: {:?}, revision: {revision:?})", pkg.url)
    } else if let Some(branch) = pkg.effective_branch() {
        format!(".package(url: {:?}, branch: {branch:?})", pkg.url)
    } else {
        format!(".package(url: {:?}, branch: \"main\")", pkg.url)
    }
}

/// Deduplicates rendered SwiftPM `.package(...)` clauses by case-insensitive package identity.
///
/// Prefers patched local `.package(path: ...)` overrides over `exact:`, `revision:`, `from:`,
/// and `branch:` clauses, emitting a deterministically sorted list.
#[must_use]
pub fn deduplicate_remote_package_clauses(clauses: &BTreeSet<String>) -> Vec<String> {
    let mut best_by_id: BTreeMap<String, (u8, &str)> = BTreeMap::new();
    for clause in clauses {
        let id = remote_clause_identity(clause);
        let rank = remote_clause_priority(clause);
        match best_by_id.get_mut(&id) {
            Some((best_rank, best_clause)) if rank > *best_rank => {
                *best_rank = rank;
                *best_clause = clause.as_str();
            }
            Some(_) => {}
            None => {
                best_by_id.insert(id, (rank, clause.as_str()));
            }
        }
    }
    let mut result: Vec<String> = best_by_id
        .into_values()
        .map(|(_, clause)| clause.to_owned())
        .collect();
    result.sort();
    result
}

fn extract_clause_quoted_value<'a>(clause: &'a str, prefix: &str) -> Option<&'a str> {
    let (_, after_prefix) = clause.split_once(prefix)?;
    let (value, _) = after_prefix.split_once('"')?;
    Some(value)
}

fn remote_clause_identity(clause: &str) -> String {
    if let Some(rel) = extract_clause_quoted_value(clause, "path: \"") {
        let trimmed = rel.trim_end_matches('/');
        let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
        return base.to_ascii_lowercase();
    }
    if let Some(url) = extract_clause_quoted_value(clause, "url: \"") {
        return spm_package_slug(url).to_ascii_lowercase();
    }
    clause.to_owned()
}

fn remote_clause_priority(clause: &str) -> u8 {
    if clause.starts_with(".package(path:") {
        5
    } else if clause.contains(", exact:") {
        4
    } else if clause.contains(", revision:") {
        3
    } else if clause.contains(", .upToNextMinor(") || clause.contains("..<\"") {
        2
    } else {
        u8::from(clause.contains(", from:"))
    }
}

fn validate_patched_spm_segment(
    label: &str,
    value: &str,
    allow_plus: bool,
) -> Result<(), XdevError> {
    let valid_chars = value.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') || (allow_plus && b == b'+')
    });
    if value.is_empty() || value == "." || value == ".." || value.contains("..") || !valid_chars {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid SwiftPM patched package {label} segment: {value:?}"),
        ));
    }
    Ok(())
}

fn hash_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_le_bytes());
    hasher.update(bytes);
}

fn compute_patched_spm_stamp(
    url: &str,
    exact: &str,
    patches: &[SpmManifestPatch],
    local_dep_overrides: &BTreeMap<String, String>,
) -> String {
    let mut hasher = Sha256::new();
    hash_len_prefixed(&mut hasher, url.as_bytes());
    hash_len_prefixed(&mut hasher, exact.as_bytes());
    for patch in patches {
        hash_len_prefixed(&mut hasher, patch.find.as_bytes());
        hash_len_prefixed(&mut hasher, patch.replace.as_bytes());
    }
    let override_count = u64::try_from(local_dep_overrides.len()).unwrap_or(u64::MAX);
    hasher.update(override_count.to_le_bytes());
    for (dep_id, rel_path) in local_dep_overrides {
        hash_len_prefixed(&mut hasher, dep_id.as_bytes());
        hash_len_prefixed(&mut hasher, rel_path.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

fn has_valid_patch_stamp(
    app_root: &SafeOutputRoot,
    target_dir: &Path,
    expected_stamp: &str,
) -> bool {
    let manifest = target_dir.join("Package.swift");
    let stamp_path = target_dir.join(PATCHED_SPM_STAMP_FILE);
    if !target_dir.exists()
        || app_root.assert_contained(target_dir).is_err()
        || app_root.assert_contained(&manifest).is_err()
        || app_root.assert_contained(&stamp_path).is_err()
    {
        return false;
    }
    let Ok(manifest_meta) = fs::symlink_metadata(&manifest) else {
        return false;
    };
    let Ok(stamp_meta) = fs::symlink_metadata(&stamp_path) else {
        return false;
    };
    if !manifest_meta.file_type().is_file() || !stamp_meta.file_type().is_file() {
        return false;
    }
    fs::read_to_string(&stamp_path).is_ok_and(|got| got == expected_stamp)
}

fn read_capped_regular_manifest(path: &Path) -> Result<String, XdevError> {
    let meta = fs::symlink_metadata(path).map_err(|err| XdevError::io(path, &err))?;
    if !meta.file_type().is_file() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("expected regular Package.swift at {}", path.display()),
        ));
    }
    let file = fs::File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let mut bytes = Vec::new();
    file.take(SPM_CONFIG_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| XdevError::io(path, &err))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > SPM_CONFIG_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("patched Package.swift exceeds {SPM_CONFIG_BYTES_MAX} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("non-UTF-8 Package.swift in {}: {err}", path.display()),
        )
    })
}

fn git_clone_spm_package(url: &str, exact: &str, staging: &Path) -> Result<(), XdevError> {
    if exact.is_empty() || exact.starts_with('-') || exact.chars().any(char::is_control) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid exact SwiftPM tag '{exact}' for '{url}'"),
        ));
    }
    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("clone")
        .arg("--depth")
        .arg("1")
        .arg("--branch")
        .arg(exact)
        .arg("--recurse-submodules")
        .arg("--shallow-submodules")
        .arg("--")
        .arg(url)
        .arg(staging)
        .output()
        .map_err(|err| XdevError::io(staging, &err))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("git clone '{url}'@{exact} failed: {stderr}"),
        ));
    }
    Ok(())
}

fn ensure_patched_spm_package(
    app_root: &SafeOutputRoot,
    pkg: &SpmPackageDep,
    identity: &str,
    variant: Option<&str>,
    patches: &[SpmManifestPatch],
    local_dep_overrides: &BTreeMap<String, String>,
) -> Result<String, XdevError> {
    ensure_patched_spm_package_with_cloner(
        app_root,
        pkg,
        identity,
        variant,
        patches,
        local_dep_overrides,
        git_clone_spm_package,
    )
}

fn ensure_patched_spm_package_with_cloner<F>(
    app_root: &SafeOutputRoot,
    pkg: &SpmPackageDep,
    identity: &str,
    variant: Option<&str>,
    patches: &[SpmManifestPatch],
    local_dep_overrides: &BTreeMap<String, String>,
    cloner: F,
) -> Result<String, XdevError>
where
    F: FnOnce(&str, &str, &Path) -> Result<(), XdevError>,
{
    let Some(exact) = pkg.effective_exact() else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "patched SwiftPM dependency '{identity}' ({}) must pin an exact version",
                pkg.url
            ),
        ));
    };
    validate_patched_spm_segment("identity", identity, false)?;
    if let Some(var) = variant {
        validate_patched_spm_segment("variant", var, true)?;
    }
    let slot = variant.unwrap_or("default");
    let rel_path = format!("PatchedPackages/{slot}/{identity}");
    let target_dir = app_root.path().join(&rel_path);
    let stamp = compute_patched_spm_stamp(&pkg.url, exact, patches, local_dep_overrides);
    if has_valid_patch_stamp(app_root, &target_dir, &stamp) {
        return Ok(format!(".package(path: {rel_path:?})"));
    }
    stage_patched_spm_package(
        app_root,
        pkg,
        identity,
        slot,
        exact,
        patches,
        local_dep_overrides,
        &target_dir,
        &stamp,
        cloner,
    )?;
    Ok(format!(".package(path: {rel_path:?})"))
}

#[expect(
    clippy::too_many_arguments,
    reason = "stages cloned and manifest-patched SPM copy inside SafeOutputRoot"
)]
fn stage_patched_spm_package<F>(
    app_root: &SafeOutputRoot,
    pkg: &SpmPackageDep,
    identity: &str,
    slot: &str,
    exact: &str,
    patches: &[SpmManifestPatch],
    local_dep_overrides: &BTreeMap<String, String>,
    target_dir: &Path,
    stamp: &str,
    cloner: F,
) -> Result<(), XdevError>
where
    F: FnOnce(&str, &str, &Path) -> Result<(), XdevError>,
{
    let patched_root = app_root.open_subdir(Path::new("PatchedPackages"))?;
    let slot_root = patched_root.open_subdir(Path::new(slot))?;
    let stage = StagingDir::create(patched_root.path())?;
    let staging_repo = stage.path().join(identity);
    cloner(&pkg.url, exact, &staging_repo)?;
    let manifest_path = staging_repo.join("Package.swift");
    let raw = read_capped_regular_manifest(&manifest_path)?;
    let patched_manifest = apply_spm_manifest_patches(&raw, patches, identity)?;
    let updated_manifest =
        rewrite_patched_manifest_local_deps(&patched_manifest, local_dep_overrides);
    fs::write(&manifest_path, updated_manifest.as_bytes())
        .map_err(|err| XdevError::io(&manifest_path, &err))?;
    let stamp_path = staging_repo.join(PATCHED_SPM_STAMP_FILE);
    fs::write(&stamp_path, stamp.as_bytes()).map_err(|err| XdevError::io(&stamp_path, &err))?;
    let dest = slot_root.assert_contained(Path::new(identity))?;
    if fs::symlink_metadata(&dest).is_ok() {
        fs::remove_dir_all(&dest).map_err(|err| XdevError::io(&dest, &err))?;
    }
    fs::rename(&staging_repo, &dest).map_err(|err| XdevError::io(&dest, &err))?;
    let _ = target_dir;
    Ok(())
}

fn spm_package_slug(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or(trimmed);
    last.strip_suffix(".git").unwrap_or(last).to_owned()
}

fn is_remote_spm_url(url: &str) -> bool {
    url.contains("://") || url.starts_with("git@")
}

fn validate_podspec_spm_url(url: &str) -> Result<(), XdevError> {
    if url.is_empty()
        || url.chars().any(char::is_control)
        || (is_remote_spm_url(url) && url.chars().any(char::is_whitespace))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "spm_dependency URL must be non-empty without whitespace or control characters",
        ));
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split('/').next().unwrap_or_default();
        if rest.contains(['?', '#'])
            || (authority.contains('@') && !(scheme == "ssh" && authority.starts_with("git@")))
        {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "SwiftPM package URL must not contain credentials, queries, or fragments: {url}"
                ),
            ));
        }
    } else if url.starts_with("git@") && url.contains(['?', '#']) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("SwiftPM SSH package URL must not contain queries or fragments: {url}"),
        ));
    }
    Ok(())
}

fn require_clean_spm_field<'a>(
    url: &str,
    field: &str,
    raw: Option<&'a str>,
) -> Result<&'a str, XdevError> {
    if raw.is_some_and(|s| s.chars().any(char::is_control)) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("spm_dependency for '{url}' has control characters in '{field}'"),
        ));
    }
    let val = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("spm_dependency for '{url}' is missing non-empty '{field}'"),
            )
        })?;
    Ok(val)
}

fn next_minor_version(min_ver: &str) -> Option<String> {
    let trimmed = min_ver.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let core = stripped.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let next_minor = minor.checked_add(1)?;
    Some(format!("{major}.{next_minor}.0"))
}

fn format_remote_spm_requirement(
    url: &str,
    req: &PodspecSpmRequirement,
) -> Result<String, XdevError> {
    match req.kind.trim() {
        "exactVersion" => {
            let ver = require_clean_spm_field(url, "version", req.version.as_deref())?;
            Ok(format!(".package(url: {url:?}, exact: {ver:?})"))
        }
        "upToNextMajorVersion" => {
            let min =
                require_clean_spm_field(url, "minimumVersion", req.minimum_version.as_deref())?;
            Ok(format!(".package(url: {url:?}, from: {min:?})"))
        }
        "upToNextMinorVersion" => {
            let min =
                require_clean_spm_field(url, "minimumVersion", req.minimum_version.as_deref())?;
            Ok(match next_minor_version(min) {
                Some(upper) => format!(".package(url: {url:?}, {min:?}..<{upper:?})"),
                None => format!(".package(url: {url:?}, from: {min:?})"),
            })
        }
        "versionRange" => {
            let min =
                require_clean_spm_field(url, "minimumVersion", req.minimum_version.as_deref())?;
            let max =
                require_clean_spm_field(url, "maximumVersion", req.maximum_version.as_deref())?;
            Ok(format!(".package(url: {url:?}, {min:?}..<{max:?})"))
        }
        "branch" => {
            let branch = require_clean_spm_field(url, "branch", req.branch.as_deref())?;
            Ok(format!(".package(url: {url:?}, branch: {branch:?})"))
        }
        "revision" => {
            let rev = require_clean_spm_field(url, "revision", req.revision.as_deref())?;
            Ok(format!(".package(url: {url:?}, revision: {rev:?})"))
        }
        other => Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("unsupported spm_dependency requirement kind '{other}' for '{url}'"),
        )),
    }
}

fn render_podspec_spm_package_clause(
    spec_base: &Path,
    dep: &PodspecSpmDependency,
) -> Result<(String, String), XdevError> {
    if dep.url.chars().any(char::is_control) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "spm_dependency URL must not contain control characters",
        ));
    }
    let url = dep.url.trim();
    validate_podspec_spm_url(url)?;
    if !is_remote_spm_url(url) {
        let raw_path = Path::new(url);
        let resolved = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            spec_base.join(raw_path)
        };
        let slug_source = if resolved.file_name().is_some_and(|n| n == "..") {
            resolved.canonicalize().unwrap_or_else(|_| resolved.clone())
        } else {
            resolved.clone()
        };
        let slug = slug_source
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty() && *s != "." && *s != "..")
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("local spm_dependency path missing package directory name: {url}"),
                )
            })?;
        return Ok((
            format!(".package(path: {:?})", resolved.to_string_lossy()),
            slug.to_owned(),
        ));
    }
    let slug = spm_package_slug(url);
    if slug.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("spm_dependency URL missing package slug: {url}"),
        ));
    }
    let clause = match dep.requirement.as_ref() {
        None => format!(".package(url: {url:?}, branch: \"main\")"),
        Some(req) => format_remote_spm_requirement(url, req)?,
    };
    Ok((clause, slug))
}

/// Collects all unique subdirectories under `root` that contain at least one `.h` or `.hpp` file.
///
/// # Errors
///
/// Returns [`XdevError`] if walking `root` fails.
pub fn collect_header_dirs(root: &Path) -> Result<Vec<PathBuf>, XdevError> {
    let mut dirs = BTreeSet::new();
    for path in walk_package_files(root)? {
        if (has_ext(&path, "h") || has_ext(&path, "hpp"))
            && let Some(parent) = path.parent()
        {
            dirs.insert(parent.to_path_buf());
        }
    }
    Ok(dirs.into_iter().collect())
}

/// Prepares `ReactCodegen` and `ReactAppDependencyProvider` targets inside `ctx.app_root`.
///
/// # Errors
///
/// Returns [`XdevError`] if copying generated sources or writing the modulemap fails.
pub fn prepare_codegen_targets(ctx: &BuildContext<'_>) -> Result<GeneratedTargetSet, XdevError> {
    let headers_dir = ctx.app_root.path().join("Headers");
    let mut out = GeneratedTargetSet::default();

    let has_subdirs = ctx.codegen_ios_dir.join("ReactCodegen").is_dir()
        || ctx
            .codegen_ios_dir
            .join("ReactAppDependencyProvider")
            .is_dir();
    if has_subdirs {
        for name in ["ReactCodegen", "ReactAppDependencyProvider"] {
            let src_dir = ctx.codegen_ios_dir.join(name);
            let dest_dir = ctx.app_root.path().join("Sources").join(name);
            if src_dir.is_dir() {
                copy_dir_into_safe_root(ctx.app_root, &src_dir, &dest_dir)?;
                #[cfg(unix)]
                ctx.app_root
                    .link_readonly(&dest_dir, &headers_dir.join(name))?;
            }
        }
    } else {
        stage_flat_codegen_targets(ctx.app_root, ctx.codegen_ios_dir, &headers_dir)?;
    }

    let codegen_dir = ctx.app_root.path().join("Sources").join("ReactCodegen");
    let modulemap = "\
module ReactCodegen {
  header \"RCTModuleProviders.h\"
  header \"RCTModulesConformingToProtocolsProvider.h\"
  header \"RCTThirdPartyComponentsProvider.h\"
  header \"RCTUnstableModulesRequiringMainQueueSetupProvider.h\"
  export *
}
";
    ctx.app_root.write_regenerable_if_changed(
        &codegen_dir.join("module.modulemap"),
        modulemap.as_bytes(),
    )?;

    let prefix_path = ctx.app_root.path().join("ExpoPrefix.h");
    ctx.app_root.write_regenerable_if_changed(
        &prefix_path,
        b"#ifdef __OBJC__\n#import <Foundation/Foundation.h>\n#import <UIKit/UIKit.h>\n#endif\n",
    )?;

    let compile_flags = base_native_c_flags(ctx, &headers_dir, &codegen_dir);
    let mut cxx_flags = compile_flags.clone();
    cxx_flags.push("-std=c++20".to_owned());

    let core_deps = core_framework_names(ctx.core_frameworks);
    let deps_json = json_array(&core_deps);
    let c_json = json_array(&compile_flags);
    let cxx_json = json_array(&cxx_flags);

    out.targets.push(format!(
        ".target(name: \"ReactCodegen\", dependencies: {deps_json}, exclude: [\"ReactCodegen.podspec\"], publicHeadersPath: \".\", cSettings: [.unsafeFlags({c_json})], cxxSettings: [.unsafeFlags({cxx_json})], linkerSettings: [.linkedFramework(\"Foundation\"), .linkedLibrary(\"c++\")])"
    ));
    out.targets.push(format!(
        ".target(name: \"ReactAppDependencyProvider\", dependencies: [\"ReactCodegen\", \"React\"], exclude: [\"ReactAppDependencyProvider.podspec\"], publicHeadersPath: \".\", cSettings: [.unsafeFlags({c_json})], cxxSettings: [.unsafeFlags({cxx_json})], linkerSettings: [.linkedFramework(\"Foundation\")])"
    ));
    out.app_dependencies
        .push("ReactAppDependencyProvider".to_owned());
    out.app_swift_flags.push("-Xcc".to_owned());
    out.app_swift_flags
        .push(format!("-I{}", headers_dir.display()));
    Ok(out)
}

fn stage_flat_codegen_targets(
    app_root: &SafeOutputRoot,
    codegen_ios_dir: &Path,
    headers_dir: &Path,
) -> Result<(), XdevError> {
    const APP_DEP_PROVIDER_FILES: &[&str] = &[
        "RCTAppDependencyProvider.h",
        "RCTAppDependencyProvider.mm",
        "ReactAppDependencyProvider.podspec",
    ];
    if !codegen_ios_dir.is_dir() {
        return Ok(());
    }
    let dep_dest = app_root.path().join("Sources/ReactAppDependencyProvider");
    let codegen_dest = app_root.path().join("Sources/ReactCodegen");
    let mut copied_dep = false;
    for name in APP_DEP_PROVIDER_FILES {
        let src = codegen_ios_dir.join(name);
        if src.is_file() {
            let bytes = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
            app_root.write_regenerable_if_changed(&dep_dest.join(name), &bytes)?;
            copied_dep = true;
        }
    }
    if copied_dep {
        #[cfg(unix)]
        app_root.link_readonly(&dep_dest, &headers_dir.join("ReactAppDependencyProvider"))?;
    }
    for entry in
        fs::read_dir(codegen_ios_dir).map_err(|err| XdevError::io(codegen_ios_dir, &err))?
    {
        let entry = entry.map_err(|err| XdevError::io(codegen_ios_dir, &err))?;
        let src = entry.path();
        let ft = entry.file_type().map_err(|err| XdevError::io(&src, &err))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ft.is_symlink() || APP_DEP_PROVIDER_FILES.contains(&name_str.as_ref()) {
            continue;
        }
        if ft.is_dir() {
            copy_dir_into_safe_root(app_root, &src, &codegen_dest.join(&name))?;
        } else if ft.is_file() {
            let bytes = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
            app_root.write_regenerable_if_changed(&codegen_dest.join(&name), &bytes)?;
        }
    }
    if codegen_dest.is_dir() {
        #[cfg(unix)]
        app_root.link_readonly(&codegen_dest, &headers_dir.join("ReactCodegen"))?;
    }
    Ok(())
}

const EXPO_OBJC_PREFIX_HEADER: &str = "_XdevExpoObjCPrefix.h";

/// Prepares `Expo_ObjC`, `Expo`, and `ExpoRegistration` bootstrap targets from installed `expo/ios`.
///
/// # Errors
///
/// Returns [`XdevError`] if `expo_pkg_root/ios` is missing or writing generated files fails.
pub fn prepare_expo_bootstrap_targets(
    ctx: &BuildContext<'_>,
    expo_pkg_root: &Path,
) -> Result<GeneratedTargetSet, XdevError> {
    let installed_ios = expo_pkg_root.join("ios");
    let objc_dir = ctx.app_root.path().join("Sources").join("Expo_ObjC");
    let objc_inc = objc_dir.join("include");
    let swift_dir = ctx.app_root.path().join("Sources").join("Expo");
    let reg_dir = ctx.app_root.path().join("Sources").join("ExpoRegistration");
    let headers_dir = ctx.app_root.path().join("Headers");

    let mut objc_headers = Vec::new();
    let mut expected_files = BTreeSet::new();
    let targets = ExpoBootstrapDirs {
        installed_ios: &installed_ios,
        objc_dir: &objc_dir,
        objc_inc: &objc_inc,
        swift_dir: &swift_dir,
        reg_dir: &reg_dir,
    };
    for file_path in walk_package_files(&installed_ios)? {
        stage_expo_bootstrap_entry(
            ctx,
            &targets,
            &file_path,
            &mut objc_headers,
            &mut expected_files,
        )?;
    }

    expected_files.insert(ctx.app_root.write_regenerable_if_changed(
        &swift_dir.join("Exports.swift"),
        b"@_exported import Expo_ObjC\n@_exported import React_RCTAppDelegate\n",
    )?);
    write_expo_objc_modulemap(
        ctx.app_root,
        &objc_inc,
        &mut objc_headers,
        ctx.core_frameworks.expo_core.is_none(),
        &mut expected_files,
    )?;
    prune_stale_bootstrap_files(ctx.app_root, &objc_dir, &expected_files)?;
    prune_stale_bootstrap_files(ctx.app_root, &swift_dir, &expected_files)?;
    prune_stale_bootstrap_files(ctx.app_root, &reg_dir, &expected_files)?;
    #[cfg(unix)]
    ctx.app_root
        .link_readonly(&objc_inc, &headers_dir.join("Expo"))?;

    let expo_swift_v6 = detect_podspec_swift_v6(&expo_pkg_root.join("Expo.podspec"));
    Ok(render_expo_bootstrap_snippets(
        ctx,
        &headers_dir,
        expo_swift_v6,
    ))
}

fn write_expo_objc_modulemap(
    app_root: &SafeOutputRoot,
    objc_inc: &Path,
    objc_headers: &mut [String],
    source_expo_core: bool,
    expected_files: &mut BTreeSet<PathBuf>,
) -> Result<(), XdevError> {
    objc_headers.sort();
    let mut header_lines: Vec<String> = objc_headers
        .iter()
        .map(|h| format!("  header {h:?}"))
        .collect();
    if source_expo_core {
        let prefix_body = concat!(
            "#pragma once\n",
            "#ifdef __OBJC__\n",
            "@import Foundation;\n",
            "@import UIKit;\n",
            "@import ExpoModulesCore;\n",
            "#endif\n",
        );
        expected_files.insert(app_root.write_regenerable_if_changed(
            &objc_inc.join(EXPO_OBJC_PREFIX_HEADER),
            prefix_body.as_bytes(),
        )?);
        header_lines.insert(0, format!("  header {EXPO_OBJC_PREFIX_HEADER:?}"));
    }
    let modulemap = format!(
        "module Expo_ObjC {{\n{}\n  export *\n}}\n",
        header_lines.join("\n")
    );
    expected_files.insert(
        app_root.write_regenerable_if_changed(
            &objc_inc.join("module.modulemap"),
            modulemap.as_bytes(),
        )?,
    );
    Ok(())
}

struct ExpoBootstrapDirs<'a> {
    installed_ios: &'a Path,
    objc_dir: &'a Path,
    objc_inc: &'a Path,
    swift_dir: &'a Path,
    reg_dir: &'a Path,
}

fn stage_expo_bootstrap_entry(
    ctx: &BuildContext<'_>,
    dirs: &ExpoBootstrapDirs<'_>,
    file_path: &Path,
    objc_headers: &mut Vec<String>,
    expected_files: &mut BTreeSet<PathBuf>,
) -> Result<(), XdevError> {
    let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    let rel = file_path
        .strip_prefix(dirs.installed_ios)
        .unwrap_or(file_path);
    if has_ext(file_path, "swift") {
        let raw = fs::read_to_string(file_path).map_err(|err| XdevError::io(file_path, &err))?;
        let prefixed =
            format!("import Expo_ObjC\nimport React_RCTAppDelegate\nimport ExpoModulesCore\n{raw}");
        let written = ctx
            .app_root
            .write_regenerable_if_changed(&dirs.swift_dir.join(rel), prefixed.as_bytes())?;
        expected_files.insert(written);
    } else if has_ext(file_path, "h") {
        let raw = fs::read(file_path).map_err(|err| XdevError::io(file_path, &err))?;
        let written = ctx
            .app_root
            .write_regenerable_if_changed(&dirs.objc_inc.join(file_name), &raw)?;
        expected_files.insert(written);
        if file_name != "Swift.h" {
            objc_headers.push(file_name.to_owned());
        }
    } else if has_ext(file_path, "m") || has_ext(file_path, "mm") {
        let raw = fs::read(file_path).map_err(|err| XdevError::io(file_path, &err))?;
        let target_dir = if is_expo_registration_objc_source(rel, file_name, &raw) {
            dirs.reg_dir
        } else {
            dirs.objc_dir
        };
        let written = ctx
            .app_root
            .write_regenerable_if_changed(&target_dir.join(file_name), &raw)?;
        expected_files.insert(written);
    }
    Ok(())
}

fn is_expo_registration_objc_source(rel: &Path, file_name: &str, source_bytes: &[u8]) -> bool {
    if file_name == "EXAppDelegatesLoader.m"
        || rel
            .components()
            .any(|component| component.as_os_str() == "ExpoLoader")
    {
        return true;
    }
    std::str::from_utf8(source_bytes).is_ok_and(|src| {
        src.contains("Expo-Swift.h")
            || src.contains("Expo/Swift.h")
            || src.contains("\"Swift.h\"")
            || src.contains("@import Expo;")
    })
}

fn prune_stale_bootstrap_files(
    app_root: &SafeOutputRoot,
    dir: &Path,
    expected: &BTreeSet<PathBuf>,
) -> Result<(), XdevError> {
    prune_stale_staged_entries(app_root, dir, expected, false, &[])
}

struct PruneOptions<'a> {
    expected: &'a BTreeSet<PathBuf>,
    prune_symlinks: bool,
    skip_dirs: &'a [&'a str],
}

fn prune_stale_staged_entries(
    app_root: &SafeOutputRoot,
    dir: &Path,
    expected: &BTreeSet<PathBuf>,
    prune_symlinks: bool,
    skip_dirs: &[&str],
) -> Result<(), XdevError> {
    let Ok(root_meta) = fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Ok(());
    }
    let opts = PruneOptions {
        expected,
        prune_symlinks,
        skip_dirs,
    };
    let mut queue = VecDeque::from([dir.to_path_buf()]);
    let mut visited = 0usize;
    while let Some(cur) = queue.pop_front() {
        let contained_parent = if cur == app_root.path() {
            app_root.path().to_path_buf()
        } else {
            app_root.assert_contained(&cur)?
        };
        let entries = fs::read_dir(&cur).map_err(|err| XdevError::io(&cur, &err))?;
        for entry in entries {
            visited = visited.saturating_add(1);
            if visited > PACKAGE_FILES_MAX {
                return Err(XdevError::new(
                    ErrorCode::IoError,
                    format!(
                        "exceeded {PACKAGE_FILES_MAX} entries pruning {}",
                        dir.display()
                    ),
                ));
            }
            let entry_path = entry.map_err(|err| XdevError::io(&cur, &err))?.path();
            prune_or_enqueue_staged_entry(
                app_root,
                &contained_parent,
                entry_path,
                &opts,
                &mut queue,
            )?;
        }
    }
    Ok(())
}

fn prune_or_enqueue_staged_entry(
    app_root: &SafeOutputRoot,
    contained_parent: &Path,
    entry_path: PathBuf,
    opts: &PruneOptions<'_>,
    queue: &mut VecDeque<PathBuf>,
) -> Result<(), XdevError> {
    let meta = fs::symlink_metadata(&entry_path).map_err(|err| XdevError::io(&entry_path, &err))?;
    if meta.file_type().is_symlink() {
        if opts.prune_symlinks
            && let Some(name) = entry_path.file_name()
        {
            let slot = contained_parent.join(name);
            if !opts.expected.contains(&slot) {
                fs::remove_file(&slot).map_err(|err| XdevError::io(&slot, &err))?;
            }
        }
        return Ok(());
    }
    if meta.is_dir() {
        let should_skip = entry_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| opts.skip_dirs.contains(&name));
        if !should_skip {
            queue.push_back(entry_path);
        }
        return Ok(());
    }
    if meta.is_file() {
        let contained = app_root.assert_contained(&entry_path)?;
        if !opts.expected.contains(&contained) {
            fs::remove_file(&contained).map_err(|err| XdevError::io(&contained, &err))?;
        }
    }
    Ok(())
}

fn expo_bootstrap_c_flags(ctx: &BuildContext<'_>, headers_dir: &Path) -> Vec<String> {
    let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
    let hermes_inc = hermes_headers_dir(&ctx.core_frameworks.hermes);
    let prefix = ctx.app_root.path().join("ExpoPrefix.h");

    let mut flags = vec![
        "-include".to_owned(),
        prefix.to_string_lossy().into_owned(),
        "-ivfsoverlay".to_owned(),
        ctx.header_bridge
            .vfs_yaml_path
            .to_string_lossy()
            .into_owned(),
        format!("-I{}", ctx.header_bridge.react_headers_dir.display()),
        format!(
            "-I{}",
            ctx.core_frameworks
                .react_dependencies
                .join("Headers")
                .display()
        ),
        format!("-I{}", headers_dir.display()),
        format!("-I{}", headers_dir.join("SwiftInterop").display()),
        format!("-I{}", derived.display()),
        "-DRCT_NEW_ARCH_ENABLED=1".to_owned(),
        format!("-I{}", hermes_inc.display()),
        format!("-I{}", ctx.swift_cpp_include.display()),
        "-DFOLLY_NO_CONFIG=1".to_owned(),
        "-DFOLLY_MOBILE=1".to_owned(),
        "-DFOLLY_USE_LIBCPP=1".to_owned(),
        "-DFOLLY_CFG_NO_COROUTINES=1".to_owned(),
        format!(
            "-fmodule-map-file={}",
            ctx.header_bridge.app_delegate_modulemap_path.display()
        ),
    ];
    if ctx.configuration == BuildConfiguration::Release {
        flags.push(RELEASE_DEFINE.to_owned());
    }
    if ctx.header_bridge.layout == ReactHeaderLayout::SynthesizedVfs {
        flags.push("-Wno-non-modular-include-in-framework-module".to_owned());
    }
    flags
}

fn render_expo_bootstrap_snippets(
    ctx: &BuildContext<'_>,
    headers_dir: &Path,
    expo_swift_v6: bool,
) -> GeneratedTargetSet {
    let c_flags = expo_bootstrap_c_flags(ctx, headers_dir);
    let mut cxx_flags = c_flags.clone();
    cxx_flags.push("-std=c++20".to_owned());

    let mut out = GeneratedTargetSet::default();
    let mut swift_flags = base_swift_cc_flags(ctx, headers_dir);
    swift_flags.extend(ctx.macro_plugin_flags.iter().cloned());
    if ctx.core_frameworks.expo_core.is_none() {
        let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
        let core_mm = format!(
            "-fmodule-map-file={}",
            derived.join("ExpoModulesCore.modulemap").display()
        );
        swift_flags.push("-Xcc".to_owned());
        swift_flags.push(core_mm.clone());
        out.app_swift_flags.push("-Xcc".to_owned());
        out.app_swift_flags.push(core_mm);
    }

    let mut core_deps = core_framework_names(ctx.core_frameworks);
    if !core_deps.iter().any(|d| d == "ExpoModulesCore") {
        core_deps.push("ExpoModulesCore".to_owned());
    }
    let mut expo_swift_deps = core_deps.clone();
    expo_swift_deps.push("Expo_ObjC".to_owned());
    expo_swift_deps.push("ReactAppDependencyProvider".to_owned());

    let mut expo_reg_deps = core_deps.clone();
    expo_reg_deps.push("Expo".to_owned());
    expo_reg_deps.push("Expo_ObjC".to_owned());

    out.targets.push(format!(
        ".target(name: \"Expo_ObjC\", dependencies: {}, publicHeadersPath: \"include\", cSettings: [.unsafeFlags({})], cxxSettings: [.unsafeFlags({})], linkerSettings: [.linkedFramework(\"Foundation\"), .linkedLibrary(\"c++\")])",
        json_array(&core_deps),
        json_array(&c_flags),
        json_array(&cxx_flags),
    ));
    let mode = if expo_swift_v6 { ".v6" } else { ".v5" };
    out.targets.push(format!(
        ".target(name: \"Expo\", dependencies: {}, swiftSettings: [.swiftLanguageMode({mode}), .unsafeFlags({})])",
        json_array(&expo_swift_deps),
        json_array(&swift_flags),
    ));
    out.swift_target_deps
        .insert("Expo".to_owned(), expo_swift_deps);
    out.targets.push(format!(
        ".target(name: \"ExpoRegistration\", dependencies: {}, publicHeadersPath: \".\", cSettings: [.unsafeFlags({})], cxxSettings: [.unsafeFlags({})], linkerSettings: [.linkedFramework(\"Foundation\"), .linkedFramework(\"UIKit\"), .linkedLibrary(\"c++\"), .unsafeFlags([\"-Xlinker\", \"-ObjC\"])])",
        json_array(&expo_reg_deps),
        json_array(&c_flags),
        json_array(&cxx_flags),
    ));
    out.app_dependencies.push("Expo".to_owned());
    out.app_dependencies.push("ExpoRegistration".to_owned());
    out
}

/// Prepares all autolinked Expo modules (prebuilt XCFrameworks + `spm-deps` first, then
/// `spm.config.json`, then built-in pod quirks, then Ruby `Pod::Spec` fallback).
///
/// # Errors
///
/// Returns [`XdevError`] if extracting a prebuilt framework or generating a target fails.
pub fn prepare_expo_module_targets(
    ctx: &BuildContext<'_>,
    manifest: &ExpoAutolinkingManifest,
) -> Result<GeneratedTargetSet, XdevError> {
    let mut out = GeneratedTargetSet::default();
    let flavor = match ctx.configuration {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };

    podspec_context(ctx).with_resolver(|resolver| {
        for module in &manifest.modules {
            emit_single_expo_module(resolver, ctx, module, flavor, &mut out)?;
        }

        Ok(out)
    })
}

fn emit_single_expo_module(
    resolver: &mut PodspecResolver<'_>,
    ctx: &BuildContext<'_>,
    module: &ExpoModuleEntry,
    flavor: &str,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    if module.package_name == "expo-modules-core" {
        return emit_expo_modules_core_companions(resolver, ctx, module, out);
    }
    if matches!(module.package_name.as_str(), "expo" | "expo-modules-jsi") {
        return Ok(());
    }
    let Some(pod) = module.pods.first() else {
        return Ok(());
    };
    let Some(pkg_root) = locate_package_root(&pod.podspec_dir) else {
        return Ok(());
    };

    let prebuilt_archive = pkg_root
        .join("prebuilds/output")
        .join(flavor)
        .join("xcframeworks")
        .join(format!("{}.tar.gz", pod.pod_name));
    if prebuilt_archive.is_file() {
        return ingest_prebuilt_expo_module(
            ctx,
            &pkg_root,
            &pod.pod_name,
            &module.package_version,
            flavor,
            &prebuilt_archive,
            out,
        );
    }

    let primary = pod.podspec_dir.join(format!("{}.podspec", pod.pod_name));
    let podspec_path = if primary.is_file() {
        primary
    } else {
        pod.podspec_dir
            .join(format!("{}.podspec.json", pod.pod_name))
    };
    let swift_v6 = detect_podspec_swift_v6(&podspec_path);

    if let Some((prod, use_sibling_package_swift)) =
        load_expo_spm_or_quirk(&module.package_name, &pod.pod_name, &pkg_root)?
    {
        let opts = SpmEmitOptions {
            is_expo_module: true,
            swift_v6,
            use_sibling_package_swift,
        };
        if emit_spm_product_targets_with_options(
            ctx,
            &pkg_root,
            &module.package_version,
            &prod,
            opts,
            out,
        )? {
            out.app_dependencies.push(pod.pod_name.clone());
        }
        return Ok(());
    }

    if podspec_path.is_file() {
        let added =
            emit_resolved_podspec_targets(resolver, ctx, &pkg_root, &podspec_path, true, out)?;
        out.app_dependencies.extend(added);
    } else {
        out.pending_packages.push(module.package_name.clone());
    }
    Ok(())
}

fn emit_expo_modules_core_companions(
    resolver: &mut PodspecResolver<'_>,
    ctx: &BuildContext<'_>,
    module: &ExpoModuleEntry,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let Some(pod) = module.pods.first() else {
        return Ok(());
    };
    let Some(pkg_root) = locate_package_root(&pod.podspec_dir) else {
        return Ok(());
    };
    let spm_path = pkg_root.join("spm.config.json");
    if !spm_path.is_file() {
        if ctx.core_frameworks.expo_core.is_some() {
            return Ok(());
        }
        let podspec_path = resolve_expo_podspec_path(&pod.podspec_dir, &pod.pod_name);
        if podspec_path.is_file() {
            let added =
                emit_resolved_podspec_targets(resolver, ctx, &pkg_root, &podspec_path, true, out)?;
            out.app_dependencies.extend(added);
        }
        return Ok(());
    }
    let cfg = read_spm_config(&spm_path)?;
    for prod in cfg.products {
        let (should_emit, swift_v6) = match prod.name.as_str() {
            "ExpoModulesCore" => (ctx.core_frameworks.expo_core.is_none(), true),
            "ExpoModulesWorklets" => (ctx.core_frameworks.expo_worklets.is_none(), true),
            _ => (prod.source_only, false),
        };
        if should_emit
            && emit_spm_product_targets_with_options(
                ctx,
                &pkg_root,
                &module.package_version,
                &prod,
                SpmEmitOptions {
                    is_expo_module: true,
                    swift_v6,
                    use_sibling_package_swift: true,
                },
                out,
            )?
        {
            if prod.name == "ExpoModulesCore" {
                stage_expo_core_interop_headers(ctx, &pkg_root)?;
            }
            out.app_dependencies.push(prod.name);
        }
    }
    Ok(())
}

fn stage_expo_core_interop_headers(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
) -> Result<(), XdevError> {
    let headers_dir = ctx.app_root.path().join("Headers");
    let swift_h = pkg_root.join("ios/ExpoModulesCore/Swift.h");
    if swift_h.is_file() {
        let _core_dir = ctx
            .app_root
            .open_subdir(Path::new("Headers/ExpoModulesCore"))?;
        #[cfg(unix)]
        ctx.app_root
            .link_readonly(&swift_h, &headers_dir.join("ExpoModulesCore/Swift.h"))?;
    }
    let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
    write_swift_interop_headers(
        ctx.app_root,
        &headers_dir.join("SwiftInterop"),
        &derived.join("ExpoModulesCore-Swift.h"),
        &["ExpoModulesCore/ExpoModulesCore-Swift.h".to_owned()],
        false,
    )?;
    Ok(())
}

fn load_expo_spm_or_quirk(
    pkg_name: &str,
    pod_name: &str,
    pkg_root: &Path,
) -> Result<Option<(SpmProduct, bool)>, XdevError> {
    let spm_path = pkg_root.join("spm.config.json");
    if spm_path.is_file() {
        let cfg = read_spm_config(&spm_path)?;
        if let Some(prod) = cfg.products.into_iter().find(|p| p.name == pod_name) {
            return Ok(Some((prod, true)));
        }
    }
    Ok(lookup_expo_quirk(pkg_name, pod_name, pkg_root).map(|prod| (prod, false)))
}

/// Prepares all React Native autolinked libraries (`external-configs/ios/<pkg>/spm.config.json`
/// first, then local `spm.config.json`, then built-in pod quirks, then Ruby `Pod::Spec` fallback).
///
/// # Errors
///
/// Returns [`XdevError`] if reading configs or generating target overlays fails.
pub fn prepare_rn_library_targets(
    ctx: &BuildContext<'_>,
    manifest: &RnAutolinkingManifest,
    autolinking_pkg_root: Option<&Path>,
    skip_packages: &BTreeSet<String>,
) -> Result<GeneratedTargetSet, XdevError> {
    let mut out = GeneratedTargetSet::default();
    podspec_context(ctx).with_resolver(|resolver| {
        for (pkg_name, dep) in &manifest.dependencies {
            if pkg_name == "expo" || skip_packages.contains(pkg_name) {
                continue;
            }
            let version = read_pkg_version(&dep.root).unwrap_or_else(|| "0.0.0".to_owned());
            if let Some((prod, use_sibling_package_swift)) = load_rn_spm_or_quirk(
                pkg_name,
                &dep.root,
                autolinking_pkg_root,
                ctx.installed_rn_packages,
            )? {
                if emit_spm_product_targets_with_options(
                    ctx,
                    &dep.root,
                    &version,
                    &prod,
                    SpmEmitOptions {
                        is_expo_module: false,
                        swift_v6: false,
                        use_sibling_package_swift,
                    },
                    &mut out,
                )? {
                    append_non_codegen_names(&prod.targets, &mut out.app_dependencies);
                }
                continue;
            }

            if let Some(ios) = &dep.platforms.ios
                && ios.podspec_path.is_file()
            {
                let added = emit_resolved_podspec_targets(
                    resolver,
                    ctx,
                    &dep.root,
                    &ios.podspec_path,
                    false,
                    &mut out,
                )?;
                out.app_dependencies.extend(added);
            } else {
                out.pending_packages.push(pkg_name.clone());
            }
        }
        Ok(out)
    })
}

fn load_rn_spm_or_quirk(
    pkg_name: &str,
    pkg_root: &Path,
    autolinking_pkg_root: Option<&Path>,
    installed_packages: &BTreeSet<String>,
) -> Result<Option<(SpmProduct, bool)>, XdevError> {
    let external_spm = autolinking_pkg_root
        .map(|root| {
            root.join("external-configs/ios")
                .join(pkg_name)
                .join("spm.config.json")
        })
        .filter(|p| p.is_file());
    let local_spm = pkg_root.join("spm.config.json");
    let (chosen_spm, use_sibling_package_swift) = if let Some(ext) = external_spm {
        (Some(ext), false)
    } else if local_spm.is_file() {
        (Some(local_spm), true)
    } else {
        (None, false)
    };

    if let Some(spm_path) = chosen_spm {
        let cfg = read_spm_config(&spm_path)?;
        if let Some(prod) = cfg.products.into_iter().next() {
            return Ok(Some((prod, use_sibling_package_swift)));
        }
    }
    Ok(
        lookup_rn_quirk_with_packages(pkg_name, pkg_root, installed_packages)
            .map(|prod| (prod, false)),
    )
}

fn ingest_prebuilt_expo_module(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    pod_name: &str,
    version: &str,
    flavor: &str,
    archive_path: &Path,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let extract_dir = ctx
        .frameworks_root
        .join(format!("{pod_name}-{version}-{flavor}"));
    let xcfw = extract_dir.join(format!("{pod_name}.xcframework"));
    if !xcfw.join("Info.plist").is_file() {
        extract_tar_gz_safely(archive_path, &extract_dir)?;
    }
    out.binary_targets.insert(pod_name.to_owned(), xcfw);
    out.app_dependencies.push(pod_name.to_owned());

    let spm_deps_dir = pkg_root.join("prebuilds/spm-deps");
    if spm_deps_dir.is_dir() {
        let entries =
            fs::read_dir(&spm_deps_dir).map_err(|err| XdevError::io(&spm_deps_dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(&spm_deps_dir, &err))?;
            let dep_name = entry.file_name().to_string_lossy().into_owned();
            let dep_xcfw = entry
                .path()
                .join(flavor)
                .join(format!("{dep_name}.xcframework"));
            if dep_xcfw.join("Info.plist").is_file() {
                out.binary_targets.insert(dep_name.clone(), dep_xcfw);
                out.app_dependencies.push(dep_name);
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct SpmEmitOptions {
    is_expo_module: bool,
    swift_v6: bool,
    use_sibling_package_swift: bool,
}

#[cfg(test)]
fn emit_spm_product_targets(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    pkg_version: &str,
    product: &SpmProduct,
    is_expo_module: bool,
    swift_v6: bool,
    out: &mut GeneratedTargetSet,
) -> Result<bool, XdevError> {
    emit_spm_product_targets_with_options(
        ctx,
        pkg_root,
        pkg_version,
        product,
        SpmEmitOptions {
            is_expo_module,
            swift_v6,
            use_sibling_package_swift: pkg_root.join("spm.config.json").is_file(),
        },
        out,
    )
}

fn emit_spm_product_targets_with_options(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    pkg_version: &str,
    product: &SpmProduct,
    opts: SpmEmitOptions,
    out: &mut GeneratedTargetSet,
) -> Result<bool, XdevError> {
    let podfile_props = read_podfile_properties(ctx.project_ios_dir);
    if let Some(when) = &product.autolink_when
        && !when.is_enabled_in(
            &podfile_props,
            ctx.installed_pod_names,
            ctx.installed_rn_packages,
        )?
    {
        return Ok(false);
    }
    let spm_pkg_map = collect_product_spm_pkg_map(ctx, product, &podfile_props, out)?;

    let vars = BTreeMap::from([
        ("PACKAGE_VERSION".to_owned(), pkg_version.to_owned()),
        (
            "REACT_NATIVE_MINOR_VERSION".to_owned(),
            ctx.rn_minor.to_owned(),
        ),
    ]);
    let headers_dir = ctx.app_root.path().join("Headers");
    let shared_header_dirs = collect_shared_pod_header_dirs(pkg_root)?;
    link_codegen_name_if_needed(ctx.app_root, pkg_root, product, &headers_dir)?;

    let effective_swift_v6 = opts.swift_v6
        || product
            .swift_language_versions
            .iter()
            .any(|ver| ver.trim().starts_with('6'));
    let pkg_layouts = if opts.use_sibling_package_swift {
        read_package_swift_layouts(pkg_root)?
    } else {
        BTreeMap::new()
    };
    let active_targets: Vec<&SpmTarget> = product
        .targets
        .iter()
        .filter(|t| !t.name.contains("_codegen_"))
        .collect();
    let local_names: BTreeSet<&str> = active_targets.iter().map(|t| t.name.as_str()).collect();

    for target in &active_targets {
        emit_single_spm_target(
            ctx,
            pkg_root,
            &product.name,
            target,
            pkg_layouts.get(&target.name),
            &product.exclude_from_umbrella,
            &local_names,
            &spm_pkg_map,
            &vars,
            &headers_dir,
            &shared_header_dirs,
            opts.is_expo_module,
            effective_swift_v6,
            out,
        )?;
    }
    if opts.is_expo_module {
        write_expo_swift_objc_reexports(ctx.app_root, &active_targets, &local_names, out)?;
    }
    Ok(true)
}

/// Writes `_XdevExports.swift` for each Swift target that needs it and removes a stale one.
///
/// [`stage_spm_swift_sources`] leaves the file in place for Expo modules, because rewriting it
/// with identical bytes changes its modification time and makes `SwiftPM` recompile the module.
fn write_expo_swift_objc_reexports(
    app_root: &SafeOutputRoot,
    active_targets: &[&SpmTarget],
    local_names: &BTreeSet<&str>,
    out: &GeneratedTargetSet,
) -> Result<(), XdevError> {
    for target in active_targets {
        if target.kind != "swift" {
            continue;
        }
        let Some(deps) = out.swift_target_deps.get(&target.name) else {
            continue;
        };
        let mut reexports = BTreeSet::new();
        for dep in deps {
            if !local_names.contains(dep.as_str()) || !dep.ends_with("ObjC") {
                continue;
            }
            let mmap = app_root
                .path()
                .join("Sources")
                .join(dep)
                .join("include/module.modulemap");
            let Ok(text) = fs::read_to_string(&mmap) else {
                continue;
            };
            if !text.contains("requires cplusplus") {
                reexports.insert(sanitize_module_ident(dep));
            }
        }
        if reexports.is_empty() {
            remove_stale_expo_reexports(app_root, &target.name)?;
            continue;
        }
        let mut body = String::new();
        for module in reexports {
            body.push_str("@_exported public import ");
            body.push_str(&module);
            body.push('\n');
        }
        let dest = app_root
            .path()
            .join("Sources")
            .join(&target.name)
            .join("_XdevExports.swift");
        app_root.write_regenerable_if_changed(&dest, body.as_bytes())?;
    }
    Ok(())
}

fn remove_stale_expo_reexports(
    app_root: &SafeOutputRoot,
    target_name: &str,
) -> Result<(), XdevError> {
    let stale = app_root
        .path()
        .join("Sources")
        .join(target_name)
        .join("_XdevExports.swift");
    if !fs::symlink_metadata(&stale).is_ok_and(|meta| meta.is_file()) {
        return Ok(());
    }
    let contained = app_root.assert_contained(&stale)?;
    fs::remove_file(&contained).map_err(|err| XdevError::io(&contained, &err))
}

fn sibling_patched_dep_overrides(
    my_id: &str,
    my_rel: &str,
    patched_rel_paths: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut overrides = BTreeMap::new();
    for (other_id, other_rel) in patched_rel_paths {
        if other_id != my_id {
            let rel = relative_path(Path::new(my_rel), Path::new(other_rel));
            overrides.insert(other_id.clone(), rel.to_string_lossy().into_owned());
        }
    }
    overrides
}

fn collect_product_spm_pkg_map(
    ctx: &BuildContext<'_>,
    product: &SpmProduct,
    podfile_props: &BTreeMap<String, String>,
    out: &mut GeneratedTargetSet,
) -> Result<BTreeMap<String, Option<String>>, XdevError> {
    let mut spm_pkg_map: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut patched_rel_paths: BTreeMap<String, String> = BTreeMap::new();
    let mut enabled_entries = Vec::new();
    for pkg in &product.spm_packages {
        let enabled = pkg.autolink_when.as_ref().is_none_or(|w| {
            w.is_enabled_in(
                podfile_props,
                ctx.installed_pod_names,
                ctx.installed_rn_packages,
            )
            .unwrap_or(false)
        });
        if !enabled {
            spm_pkg_map.insert(pkg.product_name.clone(), None);
            continue;
        }
        let identity = spm_package_identity(pkg);
        let (variant, patches) = pkg.active_manifest_patches(podfile_props)?;
        if !patches.is_empty() {
            validate_patched_spm_segment("identity", &identity, false)?;
            if let Some(var) = variant {
                validate_patched_spm_segment("variant", var, true)?;
            }
            let slot = variant.unwrap_or("default");
            patched_rel_paths.insert(
                identity.to_ascii_lowercase(),
                format!("PatchedPackages/{slot}/{identity}"),
            );
        }
        enabled_entries.push((pkg, identity, variant, patches));
    }
    for (pkg, identity, variant, patches) in enabled_entries {
        let clause = if patches.is_empty() {
            render_spm_package_clause(pkg)
        } else {
            let my_id = identity.to_ascii_lowercase();
            let my_rel = patched_rel_paths.get(&my_id).map_or("", String::as_str);
            let overrides = sibling_patched_dep_overrides(&my_id, my_rel, &patched_rel_paths);
            ensure_patched_spm_package(ctx.app_root, pkg, &identity, variant, patches, &overrides)?
        };
        out.remote_packages.insert(clause);
        spm_pkg_map.insert(pkg.product_name.clone(), Some(identity));
    }
    Ok(spm_pkg_map)
}

fn link_codegen_name_if_needed(
    app_root: &SafeOutputRoot,
    pkg_root: &Path,
    product: &SpmProduct,
    headers_dir: &Path,
) -> Result<(), XdevError> {
    let Some(codegen_name) = &product.codegen_name else {
        return Ok(());
    };
    let prefix = format!("{codegen_name}/");
    let maps_codegen = product
        .targets
        .iter()
        .flat_map(|t| t.file_mapping.iter())
        .any(|m| m.to.starts_with(&prefix));
    if maps_codegen {
        return Ok(());
    }
    let src = pkg_root
        .join("common/cpp/react/renderer/components")
        .join(codegen_name);
    if src.is_dir() {
        #[cfg(unix)]
        app_root.link_readonly(&src, &headers_dir.join(codegen_name))?;
    }
    Ok(())
}

fn collect_shared_pod_header_dirs(pkg_root: &Path) -> Result<Vec<PathBuf>, XdevError> {
    let mut dirs = BTreeSet::new();
    for rel in ["common/cpp", "Common/cpp", "cpp"] {
        let base = pkg_root.join(rel);
        if base.is_dir() {
            dirs.insert(base.clone());
            let fabric_components = base.join("react/renderer/components");
            if fabric_components.is_dir() {
                dirs.insert(fabric_components);
            }
            for sub in collect_header_dirs(&base)? {
                dirs.insert(sub);
            }
        }
    }
    Ok(dirs.into_iter().collect())
}

fn append_non_codegen_names(targets: &[SpmTarget], dest: &mut Vec<String>) {
    for target in targets {
        if !target.name.contains("_codegen_") {
            dest.push(target.name.clone());
        }
    }
}

fn resolve_framework_base_dir(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    target: &SpmTarget,
) -> Result<PathBuf, XdevError> {
    let Some(npm_pkg) = target
        .package
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(pkg_root.to_path_buf());
    };
    if npm_pkg.starts_with('/')
        || npm_pkg.starts_with('\\')
        || npm_pkg.contains("..")
        || npm_pkg.chars().any(char::is_control)
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "framework target '{}' declares invalid npm package name {npm_pkg:?}",
                target.name
            ),
        ));
    }
    let spec = format!("{npm_pkg}/package.json");
    find_pkg_in_ancestor_node_modules(pkg_root, &spec)
        .or_else(|| find_pkg_in_ancestor_node_modules(ctx.project_dir, &spec))
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                format!(
                    "framework target '{}' requires npm package '{npm_pkg}', which was not found from {}",
                    target.name,
                    pkg_root.display()
                ),
            )
        })
}

fn emit_framework_spm_target(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    target: &SpmTarget,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let base_dir = resolve_framework_base_dir(ctx, pkg_root, target)?;
    let rel_path = target
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("framework target '{}' is missing a path", target.name),
            )
        })?;
    let rel = Path::new(rel_path);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "framework target '{}' declares non-contained path {rel_path:?}",
                target.name
            ),
        ));
    }

    let xcfw_path = base_dir.join(rel);
    if !xcfw_path.is_dir() || !xcfw_path.join("Info.plist").is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "framework target '{}' xcframework not found at {}",
                target.name,
                xcfw_path.display()
            ),
        ));
    }
    out.binary_targets.insert(target.name.clone(), xcfw_path);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "dispatches Swift/Asm/C-family SPM target emission under 70 lines"
)]
fn emit_single_spm_target(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    product_name: &str,
    target: &SpmTarget,
    layout: Option<&PackageSwiftTargetLayout>,
    exclude_from_umbrella: &[String],
    local_names: &BTreeSet<&str>,
    spm_pkg_map: &BTreeMap<String, Option<String>>,
    vars: &BTreeMap<String, String>,
    headers_dir: &Path,
    shared_header_dirs: &[PathBuf],
    is_expo_module: bool,
    swift_v6: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    if target.kind == "framework" {
        return emit_framework_spm_target(ctx, pkg_root, target, out);
    }
    let (default_root_rel, roots, files) =
        collect_target_roots_and_files(ctx.app_root, pkg_root, headers_dir, target, layout)?;

    if target.kind == "asm" {
        return emit_asm_spm_target(ctx.app_root, pkg_root, &roots, target, &files, out);
    }

    let (deps, local_deps, remote_clauses) = resolve_target_dependencies(
        target,
        layout,
        local_names,
        spm_pkg_map,
        ctx,
        is_expo_module.then_some(product_name),
        out,
    );
    let enabled_products: Vec<String> = target
        .products
        .iter()
        .filter(|prod| !matches!(spm_pkg_map.get(prod.as_str()), Some(None)))
        .cloned()
        .collect();
    let mut flags = resolve_compiler_flags(
        &target.name,
        target.compiler_flags.as_ref(),
        ctx.configuration,
        vars,
    )?;
    if let Some(l) = layout {
        append_unique_flags(&mut flags.c, &l.c_defines);
        append_unique_flags(&mut flags.cxx, &l.c_defines);
    }
    let effective_resources = resolve_effective_spm_resources(target, layout, default_root_rel)?;
    if target.kind == "swift" {
        return emit_swift_spm_target(
            ctx,
            pkg_root,
            &roots,
            target,
            &files,
            &effective_resources,
            &deps,
            &local_deps,
            &enabled_products,
            &remote_clauses,
            &flags.c,
            headers_dir,
            is_expo_module,
            swift_v6,
            out,
        );
    }

    emit_c_family_spm_target(
        ctx,
        pkg_root,
        product_name,
        &roots,
        target,
        layout.and_then(|l| l.public_headers_path.as_deref()),
        exclude_from_umbrella,
        &files,
        &effective_resources,
        &deps,
        &flags,
        headers_dir,
        shared_header_dirs,
        is_expo_module,
        out,
    )
}

fn collect_target_roots_and_files<'a>(
    app_root: &SafeOutputRoot,
    pkg_root: &Path,
    headers_dir: &Path,
    target: &'a SpmTarget,
    layout: Option<&'a PackageSwiftTargetLayout>,
) -> Result<(&'a str, Vec<PathBuf>, Vec<PathBuf>), XdevError> {
    let default_root_rel = layout
        .and_then(|l| l.path.as_deref())
        .or(target.path.as_deref())
        .unwrap_or("ios");
    let roots: Vec<PathBuf> = target.paths.as_ref().map_or_else(
        || vec![pkg_root.join(default_root_rel)],
        |list| list.iter().map(|rel| pkg_root.join(rel)).collect(),
    );
    let excludes = merged_target_excludes(target, layout);
    let raw_files = collect_filtered_target_files(&roots, &excludes)?;
    let files = filter_files_by_package_swift_sources(
        &roots,
        raw_files,
        layout.map_or(&[][..], |l| l.sources.as_slice()),
    );
    apply_file_mappings(app_root, headers_dir, &roots, &files, &target.file_mapping)?;
    Ok((default_root_rel, roots, files))
}

fn merged_target_excludes(
    target: &SpmTarget,
    layout: Option<&PackageSwiftTargetLayout>,
) -> Vec<String> {
    let mut excludes = target.exclude.clone();
    if let Some(l) = layout {
        excludes.extend(l.exclude.iter().cloned());
    }
    excludes
}

fn append_unique_flags(dest: &mut Vec<String>, extra: &[String]) {
    for flag in extra {
        if !dest.contains(flag) {
            dest.push(flag.clone());
        }
    }
}

fn filter_files_by_package_swift_sources(
    roots: &[PathBuf],
    files: Vec<PathBuf>,
    sources: &[String],
) -> Vec<PathBuf> {
    if sources.is_empty() {
        return files;
    }
    let clean_sources: Vec<String> = sources
        .iter()
        .filter_map(|raw| {
            let norm = raw.replace('\\', "/");
            let trimmed = norm.trim_start_matches("./").trim_end_matches('/');
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .collect();
    if clean_sources.is_empty() {
        return files;
    }
    files
        .into_iter()
        .filter(|file| {
            if has_ext(file, "h") || has_ext(file, "hpp") {
                return true;
            }
            let root = root_of_file(roots, file);
            let rel = file
                .strip_prefix(root)
                .unwrap_or(file)
                .to_string_lossy()
                .replace('\\', "/");
            clean_sources.iter().any(|src| {
                rel == *src
                    || rel
                        .strip_prefix(src.as_str())
                        .is_some_and(|tail| tail.starts_with('/'))
            })
        })
        .collect()
}

fn resolve_effective_spm_resources(
    target: &SpmTarget,
    layout: Option<&PackageSwiftTargetLayout>,
    default_root_rel: &str,
) -> Result<Vec<SpmResource>, XdevError> {
    if !target.resources.is_empty() {
        return Ok(target.resources.clone());
    }
    let Some(l) = layout else {
        return Ok(Vec::new());
    };
    let mut resolved = Vec::with_capacity(l.resources.len());
    for res in &l.resources {
        let norm_path = normalize_pkg_relative_resource(default_root_rel, &res.path)?;
        resolved.push(SpmResource {
            path: norm_path,
            rule: res.rule.clone(),
        });
    }
    Ok(resolved)
}

fn normalize_pkg_relative_resource(base_rel: &str, res_rel: &str) -> Result<String, XdevError> {
    let mut segments: Vec<&str> = base_rel
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    for seg in res_rel.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if segments.pop().is_none() {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("SwiftPM resource path escapes package root: {res_rel:?}"),
                ));
            }
        } else {
            segments.push(seg);
        }
    }
    if segments.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("empty SwiftPM resource path resolved from {res_rel:?}"),
        ));
    }
    Ok(segments.join("/"))
}

fn collect_filtered_target_files(
    roots: &[PathBuf],
    excludes: &[String],
) -> Result<Vec<PathBuf>, XdevError> {
    let mut files = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        for file in walk_package_files(root)? {
            if !is_excluded(root, &file, excludes) {
                files.push(file);
            }
        }
    }
    Ok(files)
}

fn apply_file_mappings(
    app_root: &SafeOutputRoot,
    headers_dir: &Path,
    roots: &[PathBuf],
    files: &[PathBuf],
    mappings: &[SpmFileMapping],
) -> Result<(), XdevError> {
    for mapping in mappings {
        if mapping.kind.as_deref() == Some("symlink") {
            let dest = headers_dir.join(&mapping.to);
            let target_dir = headers_dir.join(&mapping.from);
            #[cfg(unix)]
            {
                let link_rel = relative_path(dest.parent().unwrap_or(headers_dir), &target_dir);
                app_root.link_readonly(&link_rel, &dest)?;
            }
            continue;
        }
        for file in files {
            let root = root_of_file(roots, file);
            let rel = file
                .strip_prefix(root)
                .unwrap_or(file)
                .to_string_lossy()
                .replace('\\', "/");
            if !matches_glob(&rel, &mapping.from) {
                continue;
            }
            let Some(file_name) = file.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let dest_rel = mapping.to.replace("{filename}", file_name);
            #[cfg(unix)]
            app_root.link_readonly(file, &headers_dir.join(dest_rel))?;
        }
    }
    Ok(())
}

fn emit_asm_spm_target(
    app_root: &SafeOutputRoot,
    pkg_root: &Path,
    roots: &[PathBuf],
    target: &SpmTarget,
    files: &[PathBuf],
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = app_root.path().join("Sources").join(&target.name);
    let inc = source_target.join("include");
    app_root.open_subdir(&inc)?;

    let mut include_dirs = BTreeSet::new();
    for root in roots {
        for file in walk_package_files(root)? {
            if let Some(parent) = file.parent() {
                include_dirs.insert(format!("-I{}", parent.display()));
            }
        }
    }
    for path in files {
        if has_ext(path, "S") && matches_target_pattern(roots, path, target.pattern.as_deref()) {
            let rel = relative_target_name(pkg_root, roots, target.paths.is_some(), path);
            let raw = fs::read(path).map_err(|err| XdevError::io(path, &err))?;
            app_root.write_regenerable_if_changed(&source_target.join("native").join(rel), &raw)?;
        }
    }
    let inc_vec: Vec<String> = include_dirs.into_iter().collect();
    out.targets.push(format!(
        ".target(name: {:?}, sources: [\"native\"], publicHeadersPath: \"include\", cSettings: [.unsafeFlags({})])",
        target.name,
        json_array(&inc_vec),
    ));
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "focused Swift SPM target emitter staying well under 70 lines"
)]
fn emit_swift_spm_target(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    roots: &[PathBuf],
    target: &SpmTarget,
    files: &[PathBuf],
    resources: &[SpmResource],
    deps: &[String],
    local_deps: &[String],
    enabled_products: &[String],
    remote_clauses: &[String],
    compiler_flags: &[String],
    headers_dir: &Path,
    is_expo_module: bool,
    swift_v6: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = ctx.app_root.path().join("Sources").join(&target.name);
    let mut swift_flags = base_swift_cc_flags(ctx, headers_dir);
    if is_expo_module {
        swift_flags.extend(ctx.macro_plugin_flags.iter().cloned());
    }
    swift_flags.extend(target.swift_flags.iter().cloned());
    append_spm_swift_compiler_flags(&mut swift_flags, compiler_flags);

    let bridge_inputs = SpmBridgeInputs {
        pkg_root,
        roots,
        target,
        files,
    };
    let bridge_info = if is_expo_module {
        None
    } else {
        write_spm_swift_bridge(
            ctx,
            &bridge_inputs,
            deps,
            &out.binary_targets,
            &mut swift_flags,
        )?
    };
    let (bridge, bridge_flags) = match bridge_info {
        Some((name, flags)) => (Some(name), Some(flags)),
        None => (None, None),
    };
    let prefix = build_spm_swift_import_prefix(
        &target.name,
        is_expo_module,
        local_deps,
        enabled_products,
        bridge.as_deref(),
        detect_react_import_for_paths(bridge_inputs.files),
    );

    stage_spm_swift_sources(ctx, &bridge_inputs, &source_target, &prefix, is_expo_module)?;

    let resources_clause =
        stage_spm_target_resources(ctx.app_root, pkg_root, &source_target, resources)?;
    let mode = if swift_v6 { ".v6" } else { ".v5" };
    let deps_clause = render_dependency_list(deps, remote_clauses);
    out.swift_target_deps
        .insert(target.name.clone(), deps.to_vec());
    if let Some(flags) = bridge_flags {
        out.swift_bridge_flags.insert(target.name.clone(), flags);
    }
    out.targets.push(format!(
        ".target(name: {:?}, dependencies: {deps_clause}, {resources_clause}swiftSettings: [.swiftLanguageMode({mode}), .unsafeFlags({})], linkerSettings: {})",
        target.name,
        json_array(&swift_flags),
        render_linker_settings(&target.linked_frameworks, &target.linked_libraries, false),
    ));
    Ok(())
}

fn is_swift_manifest_file(path: &Path) -> bool {
    has_ext(path, "swift")
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "Package.swift" || n.starts_with("Package@swift-"))
}

fn stage_spm_swift_sources(
    ctx: &BuildContext<'_>,
    inputs: &SpmBridgeInputs<'_>,
    source_target: &Path,
    prefix: &str,
    is_expo_module: bool,
) -> Result<(), XdevError> {
    let mut expected_files = BTreeSet::new();
    if is_expo_module {
        // `write_expo_swift_objc_reexports` decides later whether this file is still needed.
        expected_files.insert(source_target.join("_XdevExports.swift"));
    }
    for path in inputs.files {
        if !has_ext(path, "swift")
            || is_swift_manifest_file(path)
            || !matches_target_pattern(inputs.roots, path, inputs.target.pattern.as_deref())
        {
            continue;
        }
        let rel = relative_target_name(
            inputs.pkg_root,
            inputs.roots,
            inputs.target.paths.is_some(),
            path,
        );
        let raw = fs::read_to_string(path).map_err(|err| XdevError::io(path, &err))?;
        let adapted = adapt_swift_future_ios_availability(&raw, ctx.darwin_sdk_version);
        let written = ctx.app_root.write_regenerable_if_changed(
            &source_target.join(rel),
            format!("{prefix}{adapted}").as_bytes(),
        )?;
        expected_files.insert(written);
    }
    prune_stale_staged_entries(
        ctx.app_root,
        source_target,
        &expected_files,
        false,
        &["_XdevResources"],
    )
}

fn build_spm_swift_import_prefix(
    target_name: &str,
    is_expo_module: bool,
    local_deps: &[String],
    enabled_products: &[String],
    bridge: Option<&str>,
    react_import: Option<&str>,
) -> String {
    let mut lines = vec!["import Foundation".to_owned(), "import UIKit".to_owned()];
    if let Some(react) = react_import {
        lines.push(react.to_owned());
    }
    let mut imports = Vec::new();
    if is_expo_module && target_name != "ExpoModulesCore" {
        imports.push("ExpoModulesCore".to_owned());
    }
    for local in local_deps {
        if local != "Foundation" && local != "UIKit" && local != "React" && !imports.contains(local)
        {
            imports.push(local.clone());
        }
    }
    if let Some(b) = bridge {
        let b_owned = b.to_owned();
        if !imports.contains(&b_owned) {
            imports.push(b_owned);
        }
    }
    for prod in enabled_products {
        if prod != "React" && !imports.contains(prod) {
            imports.push(prod.clone());
        }
    }
    for item in &imports {
        lines.push(format!("import {item}"));
    }
    format!("{}\n", lines.join("\n"))
}

fn append_spm_swift_compiler_flags(swift_flags: &mut Vec<String>, compiler_flags: &[String]) {
    let mut iter = compiler_flags.iter();
    while let Some(flag) = iter.next() {
        if flag == "-Xcc" {
            if let Some(next) = iter.next() {
                swift_flags.push("-Xcc".to_owned());
                swift_flags.push(next.clone());
            }
        } else if flag.starts_with("-D") {
            swift_flags.push("-Xcc".to_owned());
            swift_flags.push(flag.clone());
            if !flag.contains('=') {
                swift_flags.push(flag.clone());
            }
        } else if flag.starts_with("-I")
            || flag.starts_with("-U")
            || flag.starts_with("-f")
            || flag.starts_with("-W")
        {
            swift_flags.push("-Xcc".to_owned());
            swift_flags.push(flag.clone());
        } else {
            swift_flags.push(flag.clone());
        }
    }
}

struct SpmBridgeInputs<'a> {
    pkg_root: &'a Path,
    roots: &'a [PathBuf],
    target: &'a SpmTarget,
    files: &'a [PathBuf],
}

fn is_self_swift_prologue_header(text: &str, target_name: &str) -> bool {
    text.contains(&format!("{target_name}-Swift.h")) || text.contains("swift/objc-prologue.h")
}

fn write_spm_swift_bridge(
    ctx: &BuildContext<'_>,
    inputs: &SpmBridgeInputs<'_>,
    deps: &[String],
    binary_targets: &BTreeMap<String, PathBuf>,
    swift_flags: &mut Vec<String>,
) -> Result<Option<(String, Vec<String>)>, XdevError> {
    let mut header_specs: Vec<(PathBuf, String)> = Vec::new();
    if let Some(bridging) = &inputs.target.bridging_header {
        let abs = inputs.pkg_root.join(bridging);
        if abs.is_file()
            && let Ok(text) = fs::read_to_string(&abs)
            && !is_self_swift_prologue_header(&text, &inputs.target.name)
        {
            header_specs.push((abs, text));
        }
    }
    for path in inputs.files {
        if has_ext(path, "h")
            && let Ok(text) = fs::read_to_string(path)
            && !is_self_swift_prologue_header(&text, &inputs.target.name)
            && is_swift_importable_objc_header(&text)
            && !header_specs.iter().any(|(existing, _)| existing == path)
        {
            header_specs.push((path.clone(), text));
        }
    }
    if header_specs.is_empty() {
        return Ok(None);
    }
    let bridge = inputs.target.bridge_module_name.as_deref().map_or_else(
        || format!("{}_Bridge", sanitize_module_ident(&inputs.target.name)),
        sanitize_module_ident,
    );
    let mut headers: Vec<PathBuf> = header_specs.iter().map(|(abs, _)| abs.clone()).collect();
    let header_texts: Vec<&str> = header_specs.iter().map(|(_, t)| t.as_str()).collect();
    let react_modules =
        detect_bridge_react_module_imports(ctx.header_bridge.layout, deps, &header_texts);
    if let Some(prelude) =
        write_bridge_react_prelude_if_needed(ctx.app_root, &bridge, &react_modules)?
    {
        headers.insert(0, prelude);
    }
    let map_path = write_bridge_modulemap(ctx.app_root, &bridge, &headers)?;
    let mut bridge_flags = vec![
        "-Xcc".to_owned(),
        format!("-fmodule-map-file={}", map_path.display()),
    ];
    for root in inputs.roots {
        bridge_flags.push("-Xcc".to_owned());
        bridge_flags.push(format!("-I{}", root.display()));
    }
    let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
    bridge_flags.extend(collect_bridge_swift_dep_modulemaps(
        &derived,
        &header_texts,
        deps,
        binary_targets,
    ));
    swift_flags.extend(bridge_flags.iter().cloned());
    Ok(Some((bridge, bridge_flags)))
}

#[expect(
    clippy::too_many_arguments,
    reason = "focused C/ObjC/C++ SPM target emitter staying well under 70 lines"
)]
fn emit_c_family_spm_target(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    product_name: &str,
    roots: &[PathBuf],
    target: &SpmTarget,
    public_headers_path: Option<&str>,
    exclude_from_umbrella: &[String],
    files: &[PathBuf],
    resources: &[SpmResource],
    deps: &[String],
    flags: &xdev_core::spm_config::ResolvedCompilerFlags,
    headers_dir: &Path,
    shared_header_dirs: &[PathBuf],
    is_expo_module: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = ctx.app_root.path().join("Sources").join(&target.name);
    let include_dir = source_target.join("include");
    ctx.app_root.open_subdir(&include_dir)?;

    if let Some(sh) = &target.swift_header {
        let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
        write_swift_interop_headers(
            ctx.app_root,
            &headers_dir.join("SwiftInterop"),
            &derived.join(format!("{}-Swift.h", sh.target)),
            &sh.names,
            false,
        )?;
    }

    let staged = stage_c_family_spm_files(
        ctx.app_root,
        pkg_root,
        roots,
        target,
        public_headers_path,
        files,
        &source_target,
        &include_dir,
    )?;
    copy_extra_c_sources(
        ctx.app_root,
        pkg_root,
        &source_target,
        &target.extra_sources,
    )?;
    let resources_clause =
        stage_spm_target_resources(ctx.app_root, pkg_root, &source_target, resources)?;
    let requires_cplusplus = c_target_requires_cplusplus(&target.kind, &staged.public_sources);
    let mode = if requires_cplusplus {
        CModuleMapMode::Cxx
    } else if target.kind == "c" {
        CModuleMapMode::PlainC
    } else {
        CModuleMapMode::ObjC
    };
    let _ = write_c_family_modulemap(
        ctx.app_root,
        &include_dir,
        &target.name,
        mode,
        exclude_from_umbrella,
        &staged.modulemap_rels,
    )?;
    if is_expo_module {
        link_expo_product_headers(
            ctx.app_root,
            headers_dir,
            product_name,
            &staged.include_links,
        )?;
    }

    let mut c_flags = assemble_c_target_flags(
        ctx,
        pkg_root,
        roots,
        target,
        &source_target,
        headers_dir,
        shared_header_dirs,
        &staged.header_dirs,
    );
    push_c_family_target_snippet(target, &resources_clause, deps, &mut c_flags, flags, out);
    Ok(())
}

fn push_c_family_target_snippet(
    target: &SpmTarget,
    resources_clause: &str,
    deps: &[String],
    base_flags: &mut Vec<String>,
    flags: &xdev_core::spm_config::ResolvedCompilerFlags,
    out: &mut GeneratedTargetSet,
) {
    let mut cxx_flags = base_flags.clone();
    base_flags.extend(flags.c.iter().cloned());
    cxx_flags.push("-std=c++20".to_owned());
    cxx_flags.extend(flags.cxx.iter().cloned());
    out.targets.push(format!(
        ".target(name: {:?}, dependencies: {}, sources: [\"native\"], {resources_clause}publicHeadersPath: \"include\", cSettings: [.unsafeFlags({})], cxxSettings: [.unsafeFlags({})], linkerSettings: {})",
        target.name,
        json_array(deps),
        json_array(base_flags),
        json_array(&cxx_flags),
        render_linker_settings(&target.linked_frameworks, &target.linked_libraries, true),
    ));
}

struct StagedCFamilyFiles<'a> {
    header_dirs: BTreeSet<PathBuf>,
    public_sources: Vec<&'a Path>,
    include_links: Vec<(PathBuf, PathBuf)>,
    modulemap_rels: BTreeSet<String>,
}

fn c_target_requires_cplusplus(kind: &str, staged_headers: &[&Path]) -> bool {
    kind == "cpp"
        && (staged_headers.is_empty()
            || staged_headers
                .iter()
                .any(|hdr| header_requires_cplusplus(hdr)))
}

fn collect_top_level_header_names(
    pkg_root: &Path,
    roots: &[PathBuf],
    multi_path: bool,
    pub_prefix: Option<&str>,
    files: &[PathBuf],
) -> BTreeSet<String> {
    let mut top_level = BTreeSet::new();
    for path in files {
        if !(has_ext(path, "h") || has_ext(path, "hpp")) {
            continue;
        }
        let rel = relative_target_name(pkg_root, roots, multi_path, path);
        let Some(pub_rel) = public_header_rel(&rel, pub_prefix) else {
            continue;
        };
        if let Some(base) = path.file_name()
            && pub_rel == Path::new(base)
        {
            top_level.insert(base.to_string_lossy().into_owned());
        }
    }
    top_level
}

#[expect(
    clippy::too_many_arguments,
    reason = "stages C/ObjC/C++ sources and public headers inside SafeOutputRoot"
)]
fn stage_c_family_spm_files<'a>(
    app_root: &SafeOutputRoot,
    pkg_root: &Path,
    roots: &[PathBuf],
    target: &SpmTarget,
    public_headers_path: Option<&str>,
    files: &'a [PathBuf],
    source_target: &Path,
    include_dir: &Path,
) -> Result<StagedCFamilyFiles<'a>, XdevError> {
    let pub_prefix = public_headers_path
        .map(|s| s.trim_matches('/').replace('\\', "/"))
        .filter(|s| !s.is_empty() && s != ".");
    let mut claimed_flat = collect_top_level_header_names(
        pkg_root,
        roots,
        target.paths.is_some(),
        pub_prefix.as_deref(),
        files,
    );
    let mut staged = StagedCFamilyFiles {
        header_dirs: BTreeSet::new(),
        public_sources: Vec::new(),
        include_links: Vec::new(),
        modulemap_rels: BTreeSet::new(),
    };
    for path in files {
        let rel = relative_target_name(pkg_root, roots, target.paths.is_some(), path);
        if has_ext(path, "h") || has_ext(path, "hpp") {
            if let Some(parent) = path.parent() {
                staged.header_dirs.insert(parent.to_path_buf());
            }
            #[cfg(unix)]
            app_root.link_readonly(path, &source_target.join("native").join(&rel))?;
            if let Some(pub_rel) = public_header_rel(&rel, pub_prefix.as_deref()) {
                staged.public_sources.push(path.as_path());
                stage_public_header_links(
                    app_root,
                    path,
                    include_dir,
                    &pub_rel,
                    &mut staged,
                    &mut claimed_flat,
                )?;
            }
        } else if is_c_family_source(path)
            && matches_target_pattern(roots, path, target.pattern.as_deref())
        {
            let raw = fs::read(path).map_err(|err| XdevError::io(path, &err))?;
            app_root
                .write_regenerable_if_changed(&source_target.join("native").join(&rel), &raw)?;
        }
    }
    Ok(staged)
}

fn public_header_rel(rel: &Path, pub_prefix: Option<&str>) -> Option<PathBuf> {
    let Some(pub_dir) = pub_prefix else {
        return Some(rel.to_path_buf());
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    rel_str
        .strip_prefix(pub_dir)
        .and_then(|tail| tail.strip_prefix('/'))
        .filter(|tail| !tail.is_empty())
        .map(PathBuf::from)
}

fn stage_public_header_links(
    app_root: &SafeOutputRoot,
    src_path: &Path,
    include_dir: &Path,
    pub_rel: &Path,
    staged: &mut StagedCFamilyFiles<'_>,
    claimed_flat: &mut BTreeSet<String>,
) -> Result<(), XdevError> {
    staged
        .include_links
        .push((src_path.to_path_buf(), pub_rel.to_path_buf()));
    staged
        .modulemap_rels
        .insert(pub_rel.to_string_lossy().replace('\\', "/"));
    #[cfg(unix)]
    {
        app_root.link_readonly(src_path, &include_dir.join(pub_rel))?;
        if let Some(base) = src_path.file_name() {
            let base_str = base.to_string_lossy().into_owned();
            if pub_rel != Path::new(base) && claimed_flat.insert(base_str.clone()) {
                app_root.link_readonly(src_path, &include_dir.join(base))?;
                staged.modulemap_rels.insert(base_str);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (app_root, include_dir, claimed_flat);
    Ok(())
}

fn link_expo_product_headers(
    app_root: &SafeOutputRoot,
    headers_dir: &Path,
    product_name: &str,
    include_links: &[(PathBuf, PathBuf)],
) -> Result<(), XdevError> {
    if include_links.is_empty() {
        return Ok(());
    }
    let product_headers_dir = headers_dir.join(product_name);
    if fs::symlink_metadata(&product_headers_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::remove_file(&product_headers_dir)
            .map_err(|err| XdevError::io(&product_headers_dir, &err))?;
    }
    app_root.open_subdir(&Path::new("Headers").join(product_name))?;
    #[cfg(unix)]
    for (src_path, pub_rel) in include_links {
        let pub_str = pub_rel.to_string_lossy().replace('\\', "/");
        let stripped = pub_str
            .strip_prefix(&format!("{product_name}/"))
            .unwrap_or(pub_str.as_str());
        let dest_rel = Path::new(stripped);
        app_root.link_readonly(src_path, &product_headers_dir.join(dest_rel))?;
        if let Some(base) = src_path.file_name()
            && dest_rel != Path::new(base)
            && !product_headers_dir.join(base).exists()
        {
            app_root.link_readonly(src_path, &product_headers_dir.join(base))?;
        }
    }
    Ok(())
}

fn copy_extra_c_sources(
    app_root: &SafeOutputRoot,
    pkg_root: &Path,
    source_target: &Path,
    extra_sources: &[String],
) -> Result<(), XdevError> {
    for rel in extra_sources {
        let src = pkg_root.join(rel);
        let raw = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
        let name = src
            .file_name()
            .map_or_else(|| PathBuf::from(rel), PathBuf::from);
        app_root.write_regenerable_if_changed(&source_target.join("native").join(name), &raw)?;
    }
    Ok(())
}

const CXX_HEADER_MARKERS: [&str; 14] = [
    "namespace ",
    "std::",
    "template<",
    "template <",
    "<react/",
    "#include <string>",
    "#include <vector>",
    "#include <memory>",
    "#include <functional>",
    "#include <unordered_map>",
    "#include <optional>",
    "#include <cstdint>",
    "#include <cstddef>",
    "#include <folly/",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum CppGuardFrame {
    CppOnly(bool),
    Other,
}

fn is_cpp_guard_condition(cond: &str) -> bool {
    let code = cond.split("//").next().unwrap_or("").trim();
    !code.contains('!')
        && (code == "defined(__cplusplus)"
            || code == "defined __cplusplus"
            || code.starts_with("defined(__cplusplus) &&")
            || code.starts_with("defined __cplusplus &&"))
}

fn is_ifdef_cplusplus(after_hash: &str) -> bool {
    let Some(rest) = after_hash.strip_prefix("ifdef") else {
        return false;
    };
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let ident = rest
        .trim_start()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    ident == "__cplusplus"
}

fn is_if_cplusplus(after_hash: &str) -> bool {
    after_hash
        .strip_prefix("if")
        .filter(|rest| rest.chars().next().is_some_and(char::is_whitespace))
        .is_some_and(is_cpp_guard_condition)
}

fn header_requires_cplusplus(path: &Path) -> bool {
    if has_ext(path, "hpp") || has_ext(path, "hh") || has_ext(path, "hxx") {
        return true;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let mut stack: Vec<CppGuardFrame> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(after_hash) = trimmed.strip_prefix('#').map(str::trim_start) {
            if is_ifdef_cplusplus(after_hash) || is_if_cplusplus(after_hash) {
                stack.push(CppGuardFrame::CppOnly(true));
                continue;
            }
            if after_hash.starts_with("if") {
                stack.push(CppGuardFrame::Other);
                continue;
            }
            if after_hash.starts_with("else") {
                if let Some(CppGuardFrame::CppOnly(active)) = stack.last_mut() {
                    *active = !*active;
                }
                continue;
            }
            if let Some(cond) = after_hash.strip_prefix("elif") {
                if let Some(CppGuardFrame::CppOnly(active)) = stack.last_mut() {
                    *active = is_cpp_guard_condition(cond);
                }
                continue;
            }
            if after_hash.starts_with("endif") {
                stack.pop();
                continue;
            }
        }
        if stack.contains(&CppGuardFrame::CppOnly(true)) {
            continue;
        }
        if CXX_HEADER_MARKERS
            .iter()
            .any(|marker| line.contains(marker))
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CModuleMapMode {
    PlainC,
    ObjC,
    Cxx,
}

const OBJC_MODULE_PREFIX_HEADER: &str = "_XdevObjCPrefix.h";

fn umbrella_headers_fingerprint_comment(use_dir_umbrella: bool, included_rels: &[&str]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    if !use_dir_umbrella || included_rels.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    for rel in included_rels {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
    }
    let mut comment = String::from("// xdev-umbrella-headers: ");
    for &b in hasher.finalize().iter().take(8) {
        if let (Some(&hi), Some(&lo)) =
            (HEX.get(usize::from(b >> 4)), HEX.get(usize::from(b & 0x0f)))
        {
            comment.push(char::from(hi));
            comment.push(char::from(lo));
        }
    }
    comment.push('\n');
    comment
}

fn write_c_family_modulemap(
    app_root: &SafeOutputRoot,
    include_dir: &Path,
    target_name: &str,
    mode: CModuleMapMode,
    exclude_from_umbrella: &[String],
    modulemap_rels: &BTreeSet<String>,
) -> Result<Vec<PathBuf>, XdevError> {
    let mod_name = sanitize_module_ident(target_name);
    let use_dir_umbrella = !include_dir.join(format!("{target_name}.h")).exists();
    let umbrella = if use_dir_umbrella {
        "umbrella \".\"".to_owned()
    } else {
        format!("header \"{target_name}.h\"")
    };
    let mut excluded_entries = Vec::new();
    let mut included_rels = Vec::new();
    for rel in modulemap_rels {
        let base = Path::new(rel)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(rel.as_str());
        if exclude_from_umbrella
            .iter()
            .any(|pat| pat == base || pat == rel || matches_glob(rel, pat))
        {
            excluded_entries.push(format!("  exclude header {rel:?}\n"));
        } else {
            included_rels.push(rel.as_str());
        }
    }
    let excluded_lines = excluded_entries.concat();
    let fp = umbrella_headers_fingerprint_comment(use_dir_umbrella, &included_rels);
    let mut written = Vec::new();
    let body = match mode {
        CModuleMapMode::ObjC => {
            let prefix_body = concat!(
                "#pragma once\n",
                "#ifdef __OBJC__\n",
                "#import <Foundation/Foundation.h>\n",
                "#import <UIKit/UIKit.h>\n",
                "#endif\n",
            );
            written.push(app_root.write_regenerable_if_changed(
                &include_dir.join(OBJC_MODULE_PREFIX_HEADER),
                prefix_body.as_bytes(),
            )?);
            format!(
                "{fp}module {mod_name} {{\n  header {OBJC_MODULE_PREFIX_HEADER:?}\n  {umbrella}\n{excluded_lines}  export *\n}}\n"
            )
        }
        CModuleMapMode::Cxx => format!(
            "{fp}module {mod_name} {{\n  requires cplusplus\n  {umbrella}\n{excluded_lines}  export *\n}}\n"
        ),
        CModuleMapMode::PlainC => {
            format!("{fp}module {mod_name} {{\n  {umbrella}\n{excluded_lines}  export *\n}}\n")
        }
    };
    written.push(
        app_root
            .write_regenerable_if_changed(&include_dir.join("module.modulemap"), body.as_bytes())?,
    );
    Ok(written)
}

#[expect(
    clippy::too_many_arguments,
    reason = "computes full C/ObjC/C++ header search paths for a single SPM target"
)]
fn assemble_c_target_flags(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    roots: &[PathBuf],
    target: &SpmTarget,
    source_target: &Path,
    headers_dir: &Path,
    shared_header_dirs: &[PathBuf],
    header_dirs: &BTreeSet<PathBuf>,
) -> Vec<String> {
    let codegen_dir = ctx.app_root.path().join("Sources/ReactCodegen");
    let mut flags = base_native_c_flags(ctx, headers_dir, &codegen_dir);
    for dir in shared_header_dirs {
        flags.push(format!("-I{}", dir.display()));
    }
    for root in roots {
        flags.push(format!("-I{}", root.display()));
    }
    flags.push(format!("-I{}", source_target.join("native").display()));

    let codegen_placeholder = pkg_root.join(".build/codegen/build/generated/ios/ReactCodegen");
    let codegen_placeholder_str = codegen_placeholder.to_string_lossy();
    let codegen_real_str = codegen_dir.to_string_lossy();
    for inc in &target.include_directories {
        for root in roots {
            let joined = root.join(inc);
            let replaced = joined
                .to_string_lossy()
                .replace(codegen_placeholder_str.as_ref(), codegen_real_str.as_ref());
            flags.push(format!("-I{replaced}"));
        }
    }
    for dir in header_dirs {
        flags.push(format!("-I{}", dir.display()));
    }
    if target.kind == "objc" {
        flags.push("-include".to_owned());
        flags.push(
            ctx.app_root
                .path()
                .join("ExpoPrefix.h")
                .to_string_lossy()
                .into_owned(),
        );
    }
    flags
}

fn link_header_with_flat_alias(
    app_root: &SafeOutputRoot,
    src_path: &Path,
    source_target: &Path,
    include_dir: &Path,
    rel: &Path,
) -> Result<Vec<PathBuf>, XdevError> {
    let mut expected = Vec::new();
    #[cfg(unix)]
    {
        expected.push(app_root.link_readonly(src_path, &source_target.join("native").join(rel))?);
        expected.push(app_root.link_readonly(src_path, &include_dir.join(rel))?);
        if let Some(base) = src_path.file_name() {
            let flat = include_dir.join(base);
            if !flat.exists() {
                expected.push(app_root.link_readonly(src_path, &flat)?);
            } else if let Ok(inc_canon) = fs::canonicalize(include_dir) {
                expected.push(inc_canon.join(base));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (app_root, src_path, source_target, include_dir, rel);
    }
    Ok(expected)
}

fn podspec_context<'a>(ctx: &'a BuildContext<'_>) -> PodspecResolveContext<'a> {
    PodspecResolveContext {
        cache_dir: ctx.app_root.path().parent(),
        project_dir: Some(ctx.project_dir),
        ios_dir: ctx.project_ios_dir,
        ruby_bin: ctx.ruby_bin,
        env_fingerprint: None,
    }
}

fn emit_resolved_podspec_targets(
    resolver: &mut PodspecResolver<'_>,
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    podspec_path: &Path,
    is_expo_module: bool,
    out: &mut GeneratedTargetSet,
) -> Result<Vec<String>, XdevError> {
    let spec = resolver.resolve(podspec_path)?;
    let spec_base = podspec_path.parent().unwrap_or(pkg_root);
    let mut vendored_deps = attach_vendored_frameworks(spec_base, &spec, out);
    attach_xcconfig_xcframeworks(ctx, &spec, out, &mut vendored_deps);
    collect_xcconfig_force_load_flags(ctx, &spec, out);
    let mut app_deps = vendored_deps.clone();
    let abs_files = walk_package_files(spec_base)?;
    let rel_files: Vec<String> = abs_files
        .iter()
        .filter_map(|p| p.strip_prefix(spec_base).ok())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .filter(|rel| !rel.contains("build/generated/ios/ReactCodegen/"))
        .collect();

    let (pod_bundles, pod_resource_files) = collect_podspec_resources(spec_base, &spec, &rel_files);
    out.pod_resource_bundles.extend(pod_bundles);
    let mut planned = plan_targets_from_podspec(&spec, &rel_files);
    if planned.is_empty() {
        return Ok(app_deps);
    }

    let headers_dir = ctx.app_root.path().join("Headers");
    let shared_dirs = collect_shared_pod_header_dirs(pkg_root)?;
    let xcconfig_flags = extract_xcconfig_c_flags(&spec, ctx.configuration);
    let emit_ctx = PodspecEmitContext {
        spec_base,
        spec: &spec,
        headers_dir: &headers_dir,
        shared_dirs: &shared_dirs,
        xcconfig_flags: &xcconfig_flags,
        vendored_deps: &vendored_deps,
        pod_resource_files: &pod_resource_files,
        is_expo_module,
    };
    let emitted = emit_planned_podspec_targets(ctx, pkg_root, &emit_ctx, &mut planned, out)?;
    append_unique_deps(&mut app_deps, &emitted);
    Ok(app_deps)
}

fn is_safe_bundle_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
}

fn match_glob_files(spec_base: &Path, rel_files: &[String], globs: &[String]) -> Vec<PathBuf> {
    if globs.is_empty() {
        return Vec::new();
    }
    let mut matched = BTreeSet::new();
    for rel in rel_files {
        if globs.iter().any(|pat| matches_glob(rel, pat)) {
            let abs = spec_base.join(rel);
            if abs.is_file() {
                matched.insert(abs);
            }
        }
    }
    matched.into_iter().collect()
}

fn collect_podspec_resources(
    spec_base: &Path,
    spec: &PodSpec,
    rel_files: &[String],
) -> (Vec<PodResourceBundle>, Vec<PathBuf>) {
    let mut bundles = Vec::new();
    let mut seen_all = BTreeSet::new();
    for (bundle_name, globs) in spec
        .resource_bundles
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.resource_bundles.iter()))
    {
        if !is_safe_bundle_name(bundle_name) {
            continue;
        }
        let files = match_glob_files(spec_base, rel_files, globs);
        if files.is_empty() {
            continue;
        }
        seen_all.extend(files.iter().cloned());
        bundles.push(PodResourceBundle {
            bundle_name: bundle_name.clone(),
            files,
        });
    }
    let loose_globs: Vec<String> = spec
        .resources
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.resources.iter()))
        .cloned()
        .collect();
    seen_all.extend(match_glob_files(spec_base, rel_files, &loose_globs));
    (bundles, seen_all.into_iter().collect())
}

/// Stages pod `resource_bundles` directories into `<app_root>/Resources/<Name>.bundle`.
///
/// # Errors
///
/// Returns [`XdevError`] if reading source resource files, generating `Info.plist`, or writing
/// inside `app_root` fails.
pub fn stage_pod_resource_bundles(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    bundles: &[PodResourceBundle],
) -> Result<Vec<String>, XdevError> {
    let mut staged_entries = Vec::new();
    for bundle in bundles {
        if bundle.files.is_empty() || !is_safe_bundle_name(&bundle.bundle_name) {
            continue;
        }
        let bundle_dir_name = format!("{}.bundle", bundle.bundle_name);
        let bundle_dir = res_dir.join(&bundle_dir_name);
        if bundle_dir.exists() {
            continue;
        }
        if stage_single_pod_bundle(app_root, &bundle_dir, &bundle.bundle_name, &bundle.files)? {
            staged_entries.push(format!("Resources/{bundle_dir_name}"));
        }
    }
    Ok(staged_entries)
}

pub(crate) fn append_staged_pod_resource_bundles(
    app_root: &SafeOutputRoot,
    entries: &mut Vec<String>,
    bundles: &[PodResourceBundle],
) -> Result<(), XdevError> {
    let extra = stage_pod_resource_bundles(app_root, &app_root.path().join("Resources"), bundles)?;
    if extra.is_empty() {
        return Ok(());
    }
    for entry in extra {
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.sort();
    Ok(())
}

fn stage_single_pod_bundle(
    app_root: &SafeOutputRoot,
    bundle_dir: &Path,
    bundle_name: &str,
    files: &[PathBuf],
) -> Result<bool, XdevError> {
    let mut seen_names = BTreeSet::new();
    let mut has_info_plist = false;
    for src in files {
        if !src.is_file() {
            continue;
        }
        let Some(file_name) = src.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.is_empty() || !seen_names.insert(file_name.to_owned()) {
            continue;
        }
        if file_name == "Info.plist" {
            has_info_plist = true;
        }
        let bytes = fs::read(src).map_err(|err| XdevError::io(src, &err))?;
        app_root.write_regenerable_if_changed(&bundle_dir.join(file_name), &bytes)?;
    }
    if seen_names.is_empty() {
        return Ok(false);
    }
    if !has_info_plist {
        let id_seg: String = bundle_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let info = build_bundle_info_plist(
            &format!("org.cocoapods.{id_seg}"),
            bundle_name,
            "BNDL",
            None,
            None,
        )?;
        app_root.write_regenerable_if_changed(&bundle_dir.join("Info.plist"), &info)?;
    }
    Ok(true)
}

fn reorient_expo_modules_core_targets(planned: &mut [DerivedPodTarget]) {
    let Some((s_idx, o_idx)) = find_single_swift_and_objc_indices(planned) else {
        return;
    };
    if let Some(swift) = planned.get_mut(s_idx) {
        "ExpoModulesCore".clone_into(&mut swift.name);
        swift.internal_dependencies.clear();
    }
    if let Some(objc) = planned.get_mut(o_idx) {
        "ExpoModulesCore_ObjC".clone_into(&mut objc.name);
        objc.internal_dependencies = vec!["ExpoModulesCore".to_owned()];
    }
    planned.sort_by_key(|t| match t.kind {
        DerivedTargetKind::Assembly => 0,
        DerivedTargetKind::Swift => 1,
        DerivedTargetKind::ObjcCxx => 2,
    });
}

fn emit_planned_podspec_targets(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    emit: &PodspecEmitContext<'_>,
    planned: &mut [DerivedPodTarget],
    out: &mut GeneratedTargetSet,
) -> Result<Vec<String>, XdevError> {
    if emit.spec.name == "ExpoModulesCore" {
        reorient_expo_modules_core_targets(planned);
        emit_standard_podspec_targets(ctx, emit, planned, out)?;
        return Ok(planned
            .iter()
            .filter(|t| t.kind != DerivedTargetKind::Assembly)
            .map(|t| t.name.clone())
            .collect());
    }
    if (has_nitrogen_generated_ios(pkg_root) || spec_enables_cxx_interop(emit.spec))
        && planned.len() >= 2
    {
        return emit_nitro_three_stage_podspec_targets(ctx, emit, planned, out);
    }
    if emit.is_expo_module {
        reorient_expo_mixed_targets(emit.spec_base, &emit.spec.name, planned);
    }
    apply_podspec_module_name(emit.spec, planned);
    align_mixed_swift_target_name(emit.spec_base, &emit.spec.name, planned);
    emit_standard_podspec_targets(ctx, emit, planned, out)?;
    Ok(planned_podspec_public_targets(emit.spec, planned))
}

struct PodspecEmitContext<'a> {
    spec_base: &'a Path,
    spec: &'a PodSpec,
    headers_dir: &'a Path,
    shared_dirs: &'a [PathBuf],
    xcconfig_flags: &'a [String],
    vendored_deps: &'a [String],
    pod_resource_files: &'a [PathBuf],
    is_expo_module: bool,
}

fn spec_enables_cxx_interop(spec: &PodSpec) -> bool {
    spec.pod_target_xcconfig
        .get("SWIFT_OBJC_INTEROP_MODE")
        .is_some_and(|v| v.eq_ignore_ascii_case("objcxx"))
}

fn attach_vendored_frameworks(
    spec_base: &Path,
    spec: &PodSpec,
    out: &mut GeneratedTargetSet,
) -> Vec<String> {
    let mut added = Vec::new();
    for fw_rel in spec
        .vendored_frameworks
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.vendored_frameworks.iter()))
    {
        let candidate = spec_base.join(fw_rel);
        if candidate.is_dir() && candidate.join("Info.plist").is_file() {
            let name = candidate
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(spec.name.as_str())
                .to_owned();
            out.binary_targets.insert(name.clone(), candidate);
            push_unique_dep(&mut added, &name);
        }
    }
    added
}

fn xcconfig_key_matches_sdk(key: &str, base: &str, platform_dir_suffix: &str) -> bool {
    let trimmed = key.trim();
    if trimmed.eq_ignore_ascii_case(base) {
        return true;
    }
    let Some(prefix) = trimmed.get(..base.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(base) {
        return false;
    }
    let Some(rest) = trimmed.get(base.len()..).map(str::trim) else {
        return false;
    };
    let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    let Some(sdk_pat) = inner.trim().strip_prefix("sdk=") else {
        return false;
    };
    sdk_pat
        .trim()
        .trim_end_matches('*')
        .eq_ignore_ascii_case(platform_dir_suffix)
}

fn iter_sdk_xcconfig_values<'a>(
    spec: &'a PodSpec,
    base: &'a str,
    platform_dir_suffix: &'a str,
) -> Vec<&'a str> {
    spec.pod_target_xcconfig
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.pod_target_xcconfig.iter()))
        .filter(|(k, _)| xcconfig_key_matches_sdk(k, base, platform_dir_suffix))
        .map(|(_, v)| v.as_str())
        .collect()
}

fn find_xcframework_dir(path: &Path) -> Option<PathBuf> {
    let candidate = if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xcframework"))
    {
        Some(path)
    } else {
        path.parent().filter(|parent| {
            parent
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("xcframework"))
        })
    }?;
    (candidate.is_dir() && candidate.join("Info.plist").is_file()).then(|| candidate.to_path_buf())
}

fn attach_xcconfig_xcframeworks(
    ctx: &BuildContext<'_>,
    spec: &PodSpec,
    out: &mut GeneratedTargetSet,
    added: &mut Vec<String>,
) {
    for raw in iter_sdk_xcconfig_values(spec, "FRAMEWORK_SEARCH_PATHS", ctx.platform_dir_suffix) {
        for tok in split_quoted_tokens(raw) {
            if tok.is_empty() || tok.contains("$(") || tok.contains("${") {
                continue;
            }
            let Some(xcfw) = find_xcframework_dir(Path::new(&tok)) else {
                continue;
            };
            let Some(name) = xcfw.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            if name.is_empty() || name.contains('/') || name.contains('\\') {
                continue;
            }
            push_unique_dep(added, &name);
            out.binary_targets.insert(name, xcfw);
        }
    }
}

fn is_inside_binary_target_xcframework(
    path: &Path,
    binary_targets: &BTreeMap<String, PathBuf>,
) -> bool {
    let canonical = fs::canonicalize(path).ok();
    binary_targets.values().any(|xcfw| {
        if path.starts_with(xcfw) {
            return true;
        }
        match (&canonical, fs::canonicalize(xcfw).ok()) {
            (Some(c_path), Some(c_xcfw)) => c_path.starts_with(c_xcfw),
            _ => false,
        }
    })
}

fn collect_xcconfig_force_load_flags(
    ctx: &BuildContext<'_>,
    spec: &PodSpec,
    out: &mut GeneratedTargetSet,
) {
    for raw in iter_sdk_xcconfig_values(spec, "OTHER_LDFLAGS", ctx.platform_dir_suffix) {
        let mut iter = split_quoted_tokens(raw).into_iter();
        while let Some(tok) = iter.next() {
            if tok != "-force_load" {
                continue;
            }
            let Some(path_str) = iter.next() else {
                break;
            };
            let candidate = Path::new(&path_str);
            if path_str.is_empty()
                || path_str.contains("$(")
                || path_str.contains("${")
                || !candidate.is_file()
                || is_inside_binary_target_xcframework(candidate, &out.binary_targets)
            {
                continue;
            }
            let already = out.app_linker_flags.windows(4).any(|w| {
                w.first().map(String::as_str) == Some("-Xlinker")
                    && w.get(1).map(String::as_str) == Some("-force_load")
                    && w.get(2).map(String::as_str) == Some("-Xlinker")
                    && w.get(3).map(String::as_str) == Some(path_str.as_str())
            });
            if !already {
                out.app_linker_flags.push("-Xlinker".to_owned());
                out.app_linker_flags.push("-force_load".to_owned());
                out.app_linker_flags.push("-Xlinker".to_owned());
                out.app_linker_flags.push(path_str);
            }
        }
    }
}

fn iter_xcconfig_values<'a>(spec: &'a PodSpec, key: &'a str) -> impl Iterator<Item = &'a str> {
    spec.pod_target_xcconfig
        .get(key)
        .map(String::as_str)
        .into_iter()
        .chain(
            active_subspecs(spec)
                .filter_map(move |sub| sub.pod_target_xcconfig.get(key).map(String::as_str)),
        )
}

fn append_xcconfig_compiler_flags(raw: &str, out: &mut Vec<String>) {
    let mut iter = split_quoted_tokens(raw).into_iter();
    while let Some(tok) = iter.next() {
        if matches!(
            tok.as_str(),
            "-include"
                | "-imacros"
                | "-isystem"
                | "-iquote"
                | "-idirafter"
                | "-iframework"
                | "-I"
                | "-F"
                | "-Xclang"
        ) {
            let Some(arg) = iter.next() else {
                break;
            };
            if !arg.is_empty() && !arg.contains("$(") && !arg.contains("${") {
                out.push(tok);
                out.push(arg);
            }
            continue;
        }
        if tok.is_empty()
            || tok.contains("$(")
            || tok.contains("${")
            || tok.starts_with("-l")
            || tok.starts_with("-Wl,")
        {
            continue;
        }
        if !out.contains(&tok) {
            out.push(tok);
        }
    }
}

fn collect_xcconfig_config_flags(
    spec: &PodSpec,
    base_key: &str,
    debug_key: &str,
    release_key: &str,
    configuration: BuildConfiguration,
    out: &mut Vec<String>,
) {
    let config_key = match configuration {
        BuildConfiguration::Debug => debug_key,
        BuildConfiguration::Release => release_key,
    };
    for key in [base_key, config_key] {
        for raw in iter_xcconfig_values(spec, key) {
            append_xcconfig_compiler_flags(raw, out);
        }
    }
}

fn extract_xcconfig_c_flags(spec: &PodSpec, configuration: BuildConfiguration) -> Vec<String> {
    let mut flags = Vec::new();
    let config_def_key = match configuration {
        BuildConfiguration::Debug => "GCC_PREPROCESSOR_DEFINITIONS[config=*Debug*]",
        BuildConfiguration::Release => "GCC_PREPROCESSOR_DEFINITIONS[config=*Release*]",
    };
    for key in ["GCC_PREPROCESSOR_DEFINITIONS", config_def_key] {
        for defs in iter_xcconfig_values(spec, key) {
            for tok in split_quoted_tokens(defs) {
                if tok.is_empty() || tok.contains("$(") || tok.contains("${") {
                    continue;
                }
                let flag = format!("-D{tok}");
                if !flags.contains(&flag) {
                    flags.push(flag);
                }
            }
        }
    }
    collect_xcconfig_config_flags(
        spec,
        "OTHER_CFLAGS",
        "OTHER_CFLAGS[config=*Debug*]",
        "OTHER_CFLAGS[config=*Release*]",
        configuration,
        &mut flags,
    );
    flags
}

fn extract_xcconfig_cxx_flags(spec: &PodSpec, configuration: BuildConfiguration) -> Vec<String> {
    let mut flags = Vec::new();
    collect_xcconfig_config_flags(
        spec,
        "OTHER_CPLUSPLUSFLAGS",
        "OTHER_CPLUSPLUSFLAGS[config=*Debug*]",
        "OTHER_CPLUSPLUSFLAGS[config=*Release*]",
        configuration,
        &mut flags,
    );
    flags
}

fn extract_xcconfig_header_search_dirs(spec_base: &Path, spec: &PodSpec) -> Vec<PathBuf> {
    let base_str = spec_base.to_string_lossy();
    let mut seen = BTreeSet::new();
    let mut dirs = Vec::new();
    for raw in iter_xcconfig_values(spec, "HEADER_SEARCH_PATHS") {
        for tok in split_quoted_tokens(raw) {
            let expanded = tok
                .replace("$(PODS_TARGET_SRCROOT)", &base_str)
                .replace("${PODS_TARGET_SRCROOT}", &base_str);
            if expanded.is_empty() || expanded.contains("$(") || expanded.contains("${") {
                continue;
            }
            let raw_path = Path::new(&expanded);
            let candidate = if raw_path.is_absolute() {
                raw_path.to_path_buf()
            } else {
                spec_base.join(raw_path)
            };
            if candidate.is_dir() && seen.insert(candidate.clone()) {
                dirs.push(candidate);
            }
        }
    }
    dirs
}

fn extract_xcconfig_c_standard(spec: &PodSpec) -> Option<&'static str> {
    for raw in iter_xcconfig_values(spec, "GCC_C_LANGUAGE_STANDARD") {
        let mapped = match raw.trim().to_ascii_lowercase().as_str() {
            "c89" | "ansi" => Some("c89"),
            "gnu89" => Some("gnu89"),
            "c99" => Some("c99"),
            "gnu99" => Some("gnu99"),
            "c11" => Some("c11"),
            "gnu11" => Some("gnu11"),
            "c17" | "c18" => Some("c17"),
            "gnu17" | "gnu18" => Some("gnu17"),
            "c23" => Some("c23"),
            "gnu23" => Some("gnu23"),
            _ => None,
        };
        if mapped.is_some() {
            return mapped;
        }
    }
    None
}

fn extract_xcconfig_swift_flags(spec: &PodSpec, configuration: BuildConfiguration) -> Vec<String> {
    let mut keys = vec!["OTHER_SWIFT_FLAGS"];
    match configuration {
        BuildConfiguration::Debug => keys.push("OTHER_SWIFT_FLAGS[config=*Debug*]"),
        BuildConfiguration::Release => keys.push("OTHER_SWIFT_FLAGS[config=*Release*]"),
    }
    let mut flags = Vec::new();
    for key in keys {
        for raw in iter_xcconfig_values(spec, key) {
            for tok in split_quoted_tokens(raw) {
                if !tok.is_empty() && !tok.contains("$(") && !tok.contains("${") {
                    flags.push(tok);
                }
            }
        }
    }
    flags
}

fn podspec_module_name(spec: &PodSpec) -> Option<&str> {
    spec.module_name
        .as_deref()
        .filter(|name| is_valid_swift_module_ident(name) && *name != spec.name)
        .or_else(|| {
            spec.header_dir
                .as_deref()
                .filter(|name| is_valid_swift_module_ident(name) && *name != spec.name)
        })
}

fn apply_podspec_module_name(spec: &PodSpec, planned: &mut [DerivedPodTarget]) {
    let Some(mod_name) = podspec_module_name(spec) else {
        return;
    };
    if planned.len() == 1
        && let Some(only) = planned.first_mut()
        && only.kind == DerivedTargetKind::Swift
    {
        mod_name.clone_into(&mut only.name);
        return;
    }
    let Some((s_idx, o_idx)) = find_single_swift_and_objc_indices(planned) else {
        return;
    };
    let Some(old_name) = planned.get(s_idx).map(|s| s.name.clone()) else {
        return;
    };
    if old_name != format!("{}Swift", spec.name) && old_name != spec.name {
        return;
    }
    if planned.iter().any(|t| t.name == mod_name) {
        return;
    }
    if let Some(swift) = planned.get_mut(s_idx) {
        mod_name.clone_into(&mut swift.name);
    }
    // SwiftPM normalizes punctuation in Clang module names. Preserve the Swift
    // import name and give its Objective-C sibling a distinct generated name.
    let objc_name = format!("{}_ObjC", spec.name);
    let rename_objc = sanitize_module_ident(&spec.name) == mod_name
        && planned.get(o_idx).is_some_and(|t| t.name == spec.name)
        && !planned.iter().any(|t| t.name == objc_name);
    if rename_objc && let Some(objc) = planned.get_mut(o_idx) {
        objc.name.clone_from(&objc_name);
    }
    for target in planned.iter_mut() {
        for dep in &mut target.internal_dependencies {
            if dep == &old_name {
                mod_name.clone_into(dep);
            } else if rename_objc && *dep == spec.name {
                dep.clone_from(&objc_name);
            }
        }
    }
}

fn planned_podspec_public_targets(spec: &PodSpec, planned: &[DerivedPodTarget]) -> Vec<String> {
    let mut names = match podspec_module_name(spec) {
        None => vec![spec.name.clone()],
        Some(mod_name) => {
            let mut base = Vec::new();
            if planned.iter().any(|t| t.name == mod_name) {
                base.push(mod_name.to_owned());
            }
            if planned.iter().any(|t| t.name == spec.name) && spec.name != mod_name {
                base.push(spec.name.clone());
            } else if let Some(objc) = planned.iter().find(|t| {
                t.name == format!("{}_ObjC", spec.name)
                    && t.kind == DerivedTargetKind::ObjcCxx
                    && sanitize_module_ident(&spec.name) == mod_name
            }) {
                base.push(objc.name.clone());
            }
            if base.is_empty() {
                vec![spec.name.clone()]
            } else {
                base
            }
        }
    };
    for target in planned {
        if !target.isolated_compiler_flags.is_empty() && !names.contains(&target.name) {
            names.push(target.name.clone());
        }
    }
    names
}

/// Inputs for discovering CocoaPods `s.module_name` / `s.header_dir` target aliases before
/// constructing [`BuildContext`].
#[derive(Debug)]
pub struct PodAliasDiscoveryContext<'a> {
    /// Mobile project root directory.
    pub project_dir: &'a Path,
    /// Generated SwiftPM app directory under `.xdev/build/app`.
    pub app_root: &'a Path,
    /// Optional project `ios/` directory.
    pub project_ios_dir: Option<&'a Path>,
    /// Optional explicit system `ruby` binary for Tier-4 dynamic podspec evaluation.
    pub ruby_bin: Option<&'a Path>,
    /// Optional `expo-modules-autolinking` root directory.
    pub autolinking_root: Option<&'a Path>,
    /// Build configuration (`Debug` or `Release`).
    pub configuration: BuildConfiguration,
    /// Installed React Native npm package names.
    pub installed_rn_packages: &'a BTreeSet<String>,
}

/// Discovers pod-name to SwiftPM target-name aliases declared via `s.module_name` or `s.header_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] if resolving a candidate dynamic podspec fails.
pub fn discover_podspec_target_aliases(
    ctx: &PodAliasDiscoveryContext<'_>,
    expo_manifest: &ExpoAutolinkingManifest,
    rn_manifest: &RnAutolinkingManifest,
) -> Result<BTreeMap<String, Vec<String>>, XdevError> {
    let mut aliases = BTreeMap::new();
    let candidates = collect_podspec_alias_candidates(ctx, expo_manifest, rn_manifest)?;
    let resolve_ctx = PodspecResolveContext {
        cache_dir: ctx.app_root.parent(),
        project_dir: Some(ctx.project_dir),
        ios_dir: ctx.project_ios_dir,
        ruby_bin: ctx.ruby_bin,
        env_fingerprint: None,
    };
    resolve_ctx.with_resolver(|resolver| {
        for (pod_name, pkg_root, podspec, is_expo) in candidates {
            let Ok(raw) = fs::read_to_string(&podspec) else {
                continue;
            };
            if !raw.contains("module_name") && !raw.contains("header_dir") {
                continue;
            }
            let spec = resolver.resolve(&podspec)?;
            if podspec_module_name(&spec).is_none() {
                continue;
            }
            let spec_base = podspec.parent().unwrap_or(&pkg_root);
            let rel_files: Vec<String> = walk_package_files(spec_base)?
                .iter()
                .filter_map(|p| p.strip_prefix(spec_base).ok())
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .filter(|rel| !rel.contains("build/generated/ios/ReactCodegen/"))
                .collect();
            let mut planned = plan_targets_from_podspec(&spec, &rel_files);
            if is_expo {
                reorient_expo_mixed_targets(spec_base, &spec.name, &mut planned);
            }
            apply_podspec_module_name(&spec, &mut planned);
            let public = planned_podspec_public_targets(&spec, &planned);
            if public != vec![pod_name.clone()] {
                aliases.insert(pod_name, public);
            }
        }
        Ok(aliases)
    })
}

fn collect_podspec_alias_candidates(
    ctx: &PodAliasDiscoveryContext<'_>,
    expo_manifest: &ExpoAutolinkingManifest,
    rn_manifest: &RnAutolinkingManifest,
) -> Result<Vec<(String, PathBuf, PathBuf, bool)>, XdevError> {
    let flavor = match ctx.configuration {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let mut candidates = Vec::new();
    let mut seen_pods = BTreeSet::new();
    for module in &expo_manifest.modules {
        if matches!(
            module.package_name.as_str(),
            "expo" | "expo-modules-core" | "expo-modules-jsi"
        ) {
            continue;
        }
        let Some(pod) = module.pods.first() else {
            continue;
        };
        let Some(pkg_root) = locate_package_root(&pod.podspec_dir) else {
            continue;
        };
        let prebuilt = pkg_root
            .join("prebuilds/output")
            .join(flavor)
            .join("xcframeworks")
            .join(format!("{}.tar.gz", pod.pod_name));
        if prebuilt.is_file()
            || load_expo_spm_or_quirk(&module.package_name, &pod.pod_name, &pkg_root)?.is_some()
        {
            continue;
        }
        let podspec = resolve_expo_podspec_path(&pod.podspec_dir, &pod.pod_name);
        if podspec.is_file() && seen_pods.insert(pod.pod_name.clone()) {
            candidates.push((pod.pod_name.clone(), pkg_root, podspec, true));
        }
    }
    let expo_packages = expo_manifest.packages_covering_rn(rn_manifest);
    collect_rn_alias_candidates(
        ctx,
        rn_manifest,
        &expo_packages,
        &mut seen_pods,
        &mut candidates,
    )?;
    Ok(candidates)
}

fn collect_rn_alias_candidates(
    ctx: &PodAliasDiscoveryContext<'_>,
    rn_manifest: &RnAutolinkingManifest,
    expo_packages: &BTreeSet<String>,
    seen_pods: &mut BTreeSet<String>,
    candidates: &mut Vec<(String, PathBuf, PathBuf, bool)>,
) -> Result<(), XdevError> {
    for (pkg_name, dep) in &rn_manifest.dependencies {
        if pkg_name == "expo" || expo_packages.contains(pkg_name) {
            continue;
        }
        let Some(ios) = &dep.platforms.ios else {
            continue;
        };
        if load_rn_spm_or_quirk(
            pkg_name,
            &dep.root,
            ctx.autolinking_root,
            ctx.installed_rn_packages,
        )?
        .is_some()
        {
            continue;
        }
        let pod_name = ios
            .podspec_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned();
        if !pod_name.is_empty() && ios.podspec_path.is_file() && seen_pods.insert(pod_name.clone())
        {
            candidates.push((pod_name, dep.root.clone(), ios.podspec_path.clone(), false));
        }
    }
    Ok(())
}

fn resolve_expo_podspec_path(podspec_dir: &Path, pod_name: &str) -> PathBuf {
    let primary = podspec_dir.join(format!("{pod_name}.podspec"));
    if primary.is_file() {
        primary
    } else {
        podspec_dir.join(format!("{pod_name}.podspec.json"))
    }
}

fn tokenize_compiler_flags(raw_flags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in raw_flags {
        for tok in split_quoted_tokens(entry) {
            if !tok.contains("$(") && !tok.contains("${") {
                out.push(tok);
            }
        }
    }
    out
}

fn split_quoted_tokens(entry: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut quote: Option<char> = None;
    let mut cur = String::new();
    for ch in entry.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch.is_ascii_whitespace() {
            let tok = std::mem::take(&mut cur);
            if !tok.is_empty() {
                out.push(tok);
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn sanitize_module_ident(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

fn push_unique_dep(deps: &mut Vec<String>, dep: &str) {
    if !deps.iter().any(|existing| existing == dep) {
        deps.push(dep.to_owned());
    }
}

fn append_unique_deps(deps: &mut Vec<String>, extra: &[String]) {
    for dep in extra {
        push_unique_dep(deps, dep);
    }
}

fn collect_podspec_local_pod_deps(ctx: &BuildContext<'_>, spec: &PodSpec) -> Vec<String> {
    let extra_pods = read_extra_pod_remotes(ctx.project_ios_dir);
    let mut local_deps = Vec::new();
    for dep_name in spec
        .dependencies
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.dependencies.iter()))
    {
        let pod = dep_name.split('/').next().unwrap_or(dep_name).trim();
        if pod.is_empty()
            || pod == spec.name
            || extra_pods.contains_key(pod)
            || (!ctx.installed_pod_names.contains(pod)
                && lookup_remote_spm_product(dep_name).is_some())
        {
            continue;
        }
        if pod == "RNWorklets" && !ctx.installed_rn_packages.contains("react-native-worklets") {
            continue;
        }
        if !ctx.installed_pod_names.contains(pod) {
            continue;
        }
        let Some(targets) = ctx.pod_target_aliases.get(pod) else {
            push_unique_dep(&mut local_deps, pod);
            continue;
        };
        for target in targets {
            if target != &spec.name {
                push_unique_dep(&mut local_deps, target);
            }
        }
    }
    local_deps
}

fn objc_target_imports_swift_header(spec_base: &Path, objc_target: &DerivedPodTarget) -> bool {
    objc_target
        .sources
        .iter()
        .chain(objc_target.headers.iter())
        .any(|rel| {
            fs::read_to_string(spec_base.join(rel))
                .is_ok_and(|contents| contents.contains("-Swift.h"))
        })
}

fn find_single_swift_and_objc_indices(planned: &[DerivedPodTarget]) -> Option<(usize, usize)> {
    let mut swift_idx = None;
    let mut objc_idx = None;
    for (idx, target) in planned.iter().enumerate() {
        if !target.isolated_compiler_flags.is_empty() {
            continue;
        }
        match target.kind {
            DerivedTargetKind::Swift if swift_idx.is_none() => swift_idx = Some(idx),
            DerivedTargetKind::ObjcCxx if objc_idx.is_none() => objc_idx = Some(idx),
            DerivedTargetKind::Assembly => {}
            DerivedTargetKind::Swift | DerivedTargetKind::ObjcCxx => return None,
        }
    }
    Some((swift_idx?, objc_idx?))
}

fn reorient_expo_mixed_targets(spec_base: &Path, pod_name: &str, planned: &mut [DerivedPodTarget]) {
    let Some((s_idx, o_idx)) = find_single_swift_and_objc_indices(planned) else {
        return;
    };
    if planned
        .get(o_idx)
        .is_some_and(|objc| objc_target_imports_swift_header(spec_base, objc))
    {
        return;
    }
    let old_swift_name = format!("{pod_name}Swift");
    let new_objc_name = format!("{pod_name}_ObjC");
    if let Some(objc) = planned.get_mut(o_idx) {
        objc.name.clone_from(&new_objc_name);
        objc.internal_dependencies.retain(|d| d != &old_swift_name);
    }
    if let Some(swift) = planned.get_mut(s_idx) {
        pod_name.clone_into(&mut swift.name);
        swift.internal_dependencies = vec![new_objc_name.clone()];
        swift.headers.clear();
    }
    for target in planned.iter_mut() {
        if !target.isolated_compiler_flags.is_empty() {
            for dep in &mut target.internal_dependencies {
                if dep == &old_swift_name {
                    pod_name.clone_into(dep);
                } else if dep == pod_name {
                    dep.clone_from(&new_objc_name);
                }
            }
        }
    }
    planned.sort_by_key(|t| {
        if !t.isolated_compiler_flags.is_empty() {
            return 3;
        }
        match t.kind {
            DerivedTargetKind::Assembly => 0,
            DerivedTargetKind::ObjcCxx => 1,
            DerivedTargetKind::Swift => 2,
        }
    });
}

fn align_mixed_swift_target_name(
    spec_base: &Path,
    pod_name: &str,
    planned: &mut [DerivedPodTarget],
) {
    let Some((s_idx, o_idx)) = find_single_swift_and_objc_indices(planned) else {
        return;
    };
    let old_swift_name = format!("{pod_name}Swift");
    if planned
        .get(s_idx)
        .is_none_or(|swift| swift.name != old_swift_name)
    {
        return;
    }
    let existing: BTreeSet<String> = planned.iter().map(|t| t.name.clone()).collect();
    let Some(objc) = planned.get(o_idx) else {
        return;
    };
    let Some(alias) =
        detect_swift_package_import_alias(spec_base, pod_name, &old_swift_name, objc, &existing)
    else {
        return;
    };
    if let Some(swift) = planned.get_mut(s_idx) {
        swift.name.clone_from(&alias);
    }
    for target in planned.iter_mut() {
        for dep in &mut target.internal_dependencies {
            if dep == &old_swift_name {
                dep.clone_from(&alias);
            }
        }
    }
}

fn detect_swift_package_import_alias(
    spec_base: &Path,
    pod_name: &str,
    old_swift_name: &str,
    objc: &DerivedPodTarget,
    existing: &BTreeSet<String>,
) -> Option<String> {
    let package_swift = fs::read_to_string(spec_base.join("Package.swift")).unwrap_or_default();
    for rel in objc.sources.iter().chain(objc.headers.iter()) {
        let Ok(text) = fs::read_to_string(spec_base.join(rel)) else {
            continue;
        };
        for ident in extract_swift_package_at_imports(&text) {
            if is_valid_swift_module_ident(&ident)
                && ident != pod_name
                && ident != old_swift_name
                && !existing.contains(&ident)
                && (ident.starts_with(pod_name)
                    || package_swift.contains(&format!("name: {ident:?}")))
            {
                return Some(ident);
            }
        }
    }
    None
}

fn is_valid_swift_module_ident(ident: &str) -> bool {
    !ident.is_empty()
        && !ident.chars().next().is_some_and(|c| c.is_ascii_digit())
        && ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn extract_swift_package_at_imports(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut swift_pkg_depth: usize = 0;
    for line in text.lines() {
        let trimmed = line.trim();
        if swift_pkg_depth == 0 {
            if let Some(cond) = trimmed.strip_prefix("#if")
                && cond.contains("SWIFT_PACKAGE")
            {
                swift_pkg_depth = 1;
            }
            continue;
        }
        if trimmed.starts_with("#if") {
            swift_pkg_depth = swift_pkg_depth.saturating_add(1);
        } else if trimmed.starts_with("#endif") {
            swift_pkg_depth = swift_pkg_depth.saturating_sub(1);
        } else if swift_pkg_depth == 1
            && (trimmed.starts_with("#elif") || trimmed.starts_with("#else"))
        {
            swift_pkg_depth = 0;
        } else if let Some(rest) = trimmed.strip_prefix("@import")
            && rest.chars().next().is_some_and(char::is_whitespace)
            && let Some(ident) = rest.trim().split([';', ' ', '\t']).next()
        {
            found.push(ident.to_owned());
        }
    }
    found
}

fn collect_podspec_compiler_flags(spec: &PodSpec) -> Vec<String> {
    let raw: Vec<String> = spec
        .compiler_flags
        .iter()
        .chain(
            active_subspecs(spec)
                .filter(|sub| !is_isolated_objc_subspec(spec, sub))
                .flat_map(|sub| sub.compiler_flags.iter()),
        )
        .cloned()
        .collect();
    tokenize_compiler_flags(&raw)
}

fn collect_podspec_linker_inputs(spec: &PodSpec) -> (Vec<String>, Vec<String>) {
    let mut frameworks = Vec::new();
    for fw in spec
        .frameworks
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.frameworks.iter()))
    {
        if !frameworks.contains(fw) {
            frameworks.push(fw.clone());
        }
    }
    let mut libraries = Vec::new();
    for lib in spec
        .libraries
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.libraries.iter()))
    {
        if !libraries.contains(lib) {
            libraries.push(lib.clone());
        }
    }
    (frameworks, libraries)
}

fn render_podspec_linker_settings(spec: &PodSpec, with_objc: bool) -> String {
    let (frameworks, libraries) = collect_podspec_linker_inputs(spec);
    render_linker_settings(&frameworks, &libraries, with_objc)
}

fn build_objc_extra_flags<'a>(
    merged_c_flags: &'a [String],
    derived_target: &DerivedPodTarget,
    isolated_buf: &'a mut Vec<String>,
) -> &'a [String] {
    if derived_target.isolated_compiler_flags.is_empty() {
        return merged_c_flags;
    }
    isolated_buf.clear();
    isolated_buf.extend(merged_c_flags.iter().cloned());
    isolated_buf.extend(tokenize_compiler_flags(
        &derived_target.isolated_compiler_flags,
    ));
    isolated_buf.as_slice()
}

fn collect_merged_podspec_c_flags(
    ctx: &BuildContext<'_>,
    emit: &PodspecEmitContext<'_>,
) -> Vec<String> {
    let mut merged = collect_podspec_compiler_flags(emit.spec);
    merged.extend(emit.xcconfig_flags.iter().cloned());
    if emit.spec.name == "ExpoModulesCore" {
        if !merged
            .iter()
            .any(|f| f.starts_with("-DREACT_NATIVE_TARGET_VERSION="))
        {
            merged.push(format!("-DREACT_NATIVE_TARGET_VERSION={}", ctx.rn_minor));
        }
        if !merged.iter().any(|f| f == "-DUSE_HERMES") {
            merged.push("-DUSE_HERMES".to_owned());
        }
    }
    merged
}

fn push_remote_compat_flags(
    ctx: &BuildContext<'_>,
    remote_deps: &PodspecRemoteDeps,
    flags: &mut Vec<String>,
) {
    if remote_deps.has_quoted_shims {
        flags.push("-iquote".to_owned());
        flags.push(
            ctx.app_root
                .path()
                .join("Headers/QuotedCompat")
                .to_string_lossy()
                .into_owned(),
        );
    }
    for prefix_header in &remote_deps.prefix_headers {
        flags.push("-include".to_owned());
        flags.push(prefix_header.to_string_lossy().into_owned());
    }
}

fn emit_standard_podspec_targets(
    ctx: &BuildContext<'_>,
    emit: &PodspecEmitContext<'_>,
    planned: &[DerivedPodTarget],
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let remote_deps = collect_podspec_remote_deps(ctx, emit.spec_base, emit.spec, out)?;
    let remote_clauses = remote_deps.clauses.as_slice();
    let local_pod_deps = collect_podspec_local_pod_deps(ctx, emit.spec);
    let mut merged_c_flags = collect_merged_podspec_c_flags(ctx, emit);
    push_remote_compat_flags(ctx, &remote_deps, &mut merged_c_flags);
    let swift_targets: BTreeSet<&str> = planned
        .iter()
        .filter(|t| t.kind == DerivedTargetKind::Swift)
        .map(|t| t.name.as_str())
        .collect();
    for derived_target in planned {
        let mut deps = normalize_base_deps(ctx.core_frameworks, emit.is_expo_module);
        if derived_target.name == "ExpoModulesCore" {
            deps.retain(|d| d != "ExpoModulesCore");
        }
        append_unique_deps(&mut deps, &local_pod_deps);
        append_unique_deps(&mut deps, emit.vendored_deps);
        append_unique_deps(&mut deps, &derived_target.internal_dependencies);
        match derived_target.kind {
            DerivedTargetKind::Swift => emit_podspec_swift_target(
                ctx,
                emit.spec_base,
                emit.spec,
                derived_target,
                &deps,
                remote_clauses,
                emit.headers_dir,
                emit.pod_resource_files,
                emit.is_expo_module,
                false,
                out,
            )?,
            DerivedTargetKind::ObjcCxx => {
                if derived_target.isolated_compiler_flags.is_empty() {
                    write_objc_swift_interop_if_mixed(
                        ctx,
                        emit.headers_dir,
                        emit.spec,
                        derived_target,
                        &swift_targets,
                    )?;
                }
                let mut isolated_buf = Vec::new();
                let extra_flags =
                    build_objc_extra_flags(&merged_c_flags, derived_target, &mut isolated_buf);
                let cfg = PodCxxTarget {
                    spec_base: emit.spec_base,
                    spec: emit.spec,
                    extra_flags,
                    target: derived_target,
                    deps: &deps,
                    remote_clauses,
                    headers_dir: emit.headers_dir,
                    shared_dirs: emit.shared_dirs,
                    cxx_public_headers: None,
                };
                write_objc_podspec_target(ctx, &cfg, out)?;
            }
            DerivedTargetKind::Assembly => {
                emit_podspec_asm_target(ctx.app_root, emit.spec_base, derived_target, out)?;
            }
        }
    }
    Ok(())
}

fn prepare_nitro_base_deps(
    ctx: &BuildContext<'_>,
    emit: &PodspecEmitContext<'_>,
) -> Result<Vec<String>, XdevError> {
    let mut base_deps = normalize_base_deps(ctx.core_frameworks, emit.is_expo_module);
    let local_pod_deps = collect_podspec_local_pod_deps(ctx, emit.spec);
    append_unique_deps(&mut base_deps, &local_pod_deps);
    append_unique_deps(&mut base_deps, emit.vendored_deps);
    if emit.spec.name == "NitroModules" {
        let nitro_spec_dir = ctx
            .app_root
            .path()
            .join("Sources/ReactCodegen/NitroModulesSpec");
        if nitro_spec_dir.is_dir() && !emit.headers_dir.join("NitroModulesSpec").exists() {
            ctx.app_root
                .link_readonly(&nitro_spec_dir, &emit.headers_dir.join("NitroModulesSpec"))?;
        }
    } else if ctx
        .installed_rn_packages
        .contains("react-native-nitro-modules")
    {
        push_unique_dep(&mut base_deps, "NitroModules_Cxx");
    }
    Ok(base_deps)
}

fn emit_nitro_three_stage_podspec_targets(
    ctx: &BuildContext<'_>,
    emit: &PodspecEmitContext<'_>,
    planned: &[DerivedPodTarget],
    out: &mut GeneratedTargetSet,
) -> Result<Vec<String>, XdevError> {
    let swift_orig = planned.iter().find(|t| t.kind == DerivedTargetKind::Swift);
    let objc_orig = planned
        .iter()
        .find(|t| t.kind == DerivedTargetKind::ObjcCxx);
    let (Some(swift_t), Some(objc_t)) = (swift_orig, objc_orig) else {
        emit_standard_podspec_targets(ctx, emit, planned, out)?;
        return Ok(vec![emit.spec.name.clone()]);
    };

    let (reg_sources, cxx_sources): (Vec<String>, Vec<String>) = objc_t
        .sources
        .iter()
        .cloned()
        .partition(|rel| is_nitrogen_registration_source(rel));

    let cxx_name = format!("{}_Cxx", emit.spec.name);
    let swift_name = emit.spec.name.clone();
    let reg_name = format!("{}Registration", emit.spec.name);
    let base_deps = prepare_nitro_base_deps(ctx, emit)?;
    let remote_deps = collect_podspec_remote_deps(ctx, emit.spec_base, emit.spec, out)?;
    let remote_clauses = remote_deps.clauses.as_slice();
    let pub_headers = resolve_cxx_interop_public_headers(emit.spec, &objc_t.headers);
    let mut merged_c_flags = collect_podspec_compiler_flags(emit.spec);
    merged_c_flags.extend(emit.xcconfig_flags.iter().cloned());
    push_remote_compat_flags(ctx, &remote_deps, &mut merged_c_flags);

    let stage_cfg = NitroStageConfig {
        spec_base: emit.spec_base,
        spec: emit.spec,
        swift_t,
        objc_t,
        base_deps: &base_deps,
        remote_clauses,
        pub_headers: &pub_headers,
        merged_c_flags: &merged_c_flags,
        cxx_name: &cxx_name,
        swift_name: &swift_name,
        headers_dir: emit.headers_dir,
        shared_dirs: emit.shared_dirs,
        pod_resource_files: emit.pod_resource_files,
        is_expo_module: emit.is_expo_module,
    };
    emit_nitro_cxx_and_swift_stages(ctx, &stage_cfg, cxx_sources, out)?;
    if reg_sources.is_empty() {
        return Ok(vec![swift_name]);
    }
    emit_nitro_registration_stage(ctx, &stage_cfg, &reg_name, reg_sources, out)
}

struct NitroStageConfig<'a> {
    spec_base: &'a Path,
    spec: &'a PodSpec,
    swift_t: &'a DerivedPodTarget,
    objc_t: &'a DerivedPodTarget,
    base_deps: &'a [String],
    remote_clauses: &'a [String],
    pub_headers: &'a [String],
    merged_c_flags: &'a [String],
    cxx_name: &'a str,
    swift_name: &'a str,
    headers_dir: &'a Path,
    shared_dirs: &'a [PathBuf],
    pod_resource_files: &'a [PathBuf],
    is_expo_module: bool,
}

fn push_unique_clause(clauses: &mut Vec<String>, clause: &str) {
    if !clauses.iter().any(|existing| existing == clause) {
        clauses.push(clause.to_owned());
    }
}

fn active_subspecs(spec: &PodSpec) -> impl Iterator<Item = &PodSpec> {
    core_active_subspecs(spec).into_iter()
}

const EXTRA_PODS_MAX: usize = 64;

fn is_safe_extra_pod_name(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(char::is_control)
        && !name.chars().any(char::is_whitespace)
        && !name.contains(['"', '\\', '/'])
}

fn is_safe_extra_pod_ref(val: &str) -> bool {
    !val.is_empty() && !val.chars().any(char::is_control) && !val.contains(['"', '\\'])
}

fn format_extra_pod_package_clause(
    obj: &serde_json::Map<String, serde_json::Value>,
    git: &str,
) -> String {
    let clean = |k: &str| {
        obj.get(k)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| is_safe_extra_pod_ref(v))
    };
    if let Some(rev) = clean("commit").or_else(|| clean("tag")) {
        format!(".package(url: {git:?}, revision: {rev:?})")
    } else if let Some(branch) = clean("branch") {
        format!(".package(url: {git:?}, branch: {branch:?})")
    } else if let Some(ver) = clean("version") {
        format!(".package(url: {git:?}, from: {ver:?})")
    } else {
        format!(".package(url: {git:?}, branch: \"main\")")
    }
}

#[derive(Clone)]
pub(crate) enum PodSource {
    Package(String),
    Binary(String),
}

impl PodSource {
    pub(crate) fn register(&self, packages: &mut BTreeSet<String>, targets: &mut Vec<String>) {
        match self {
            Self::Package(clause) => {
                packages.insert(clause.clone());
            }
            Self::Binary(clause) => push_unique_clause(targets, clause),
        }
    }
}

pub(crate) type PodRemotes = BTreeMap<String, (PodSource, String)>;

fn binary_mapping(product: &str, url: &str, checksum: &str) -> (PodSource, String) {
    let target = format!(".binaryTarget(name: {product:?}, url: {url:?}, checksum: {checksum:?})");
    (
        PodSource::Binary(target),
        format!(".target(name: {product:?})"),
    )
}

pub(crate) fn mapped_binary(pod: &str, reqs: &[String]) -> Option<(PodSource, String)> {
    let entry = crate::pod_quirks::binary_pod(pod, reqs)?;
    Some(binary_mapping(entry.product, entry.url, entry.checksum))
}

fn extra_pod_mapping(item: &serde_json::Value) -> Option<(String, (PodSource, String))> {
    let obj = item.as_object()?;
    let field = |key: &str| obj.get(key)?.as_str().map(str::trim);
    let name = field("name").filter(|s| is_safe_extra_pod_name(s))?;
    let product = match obj.get("product") {
        None => name,
        Some(_) => field("product").filter(|s| is_safe_extra_pod_name(s))?,
    };
    let binary = obj.contains_key("url") || obj.contains_key("checksum");
    let url = field(if binary { "url" } else { "git" })?;
    if !url.starts_with("https://")
        || url.starts_with("https:///")
        || url.contains(['"', '\\'])
        || validate_podspec_spm_url(url).is_err()
    {
        return None;
    }
    let (source, dependency) = if binary {
        let checksum = field("checksum")?;
        if obj.contains_key("git")
            || !Path::new(url)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
            || checksum.len() != 64
            || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let checksum = checksum.to_ascii_lowercase();
        binary_mapping(product, url, &checksum)
    } else {
        let slug = spm_package_slug(url);
        if !is_safe_extra_pod_name(&slug) {
            return None;
        }
        (
            PodSource::Package(format_extra_pod_package_clause(obj, url)),
            format!(".product(name: {product:?}, package: {slug:?})"),
        )
    };
    Some((name.to_owned(), (source, dependency)))
}

pub(crate) fn read_extra_pod_remotes(project_ios_dir: Option<&Path>) -> PodRemotes {
    let props = read_podfile_properties(project_ios_dir);
    let Some(raw_json) = props.get("apple.extraPods") else {
        return BTreeMap::new();
    };
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(raw_json) else {
        return BTreeMap::new();
    };
    items
        .iter()
        .take(EXTRA_PODS_MAX)
        .filter_map(extra_pod_mapping)
        .collect()
}

struct PodspecRemoteDeps {
    clauses: Vec<String>,
    has_quoted_shims: bool,
    prefix_headers: Vec<PathBuf>,
}

/// React Native ships these CocoaPods components together in its prebuilt frameworks.
pub(crate) fn react_native_supplies_pod(pod: &str) -> bool {
    pod.starts_with("React-")
        || matches!(
            pod,
            "React"
                | "ReactCommon"
                | "ReactNativeDependencies"
                | "ReactCodegen"
                | "ReactAppDependencyProvider"
                | "FBReactNativeSpec"
                | "FBLazyVector"
                | "RCT-Folly"
                | "RCTDeprecation"
                | "RCTRequired"
                | "RCTTypeSafety"
                | "RCTSwiftUI"
                | "RCTSwiftUIWrapper"
                | "Yoga"
                | "hermes-engine"
                | "DoubleConversion"
                | "boost"
                | "fast_float"
                | "fmt"
                | "glog"
        )
}

fn needs_pod_provider(ctx: &BuildContext<'_>, spec: &PodSpec, pod: &str) -> bool {
    if pod.is_empty()
        || pod == spec.name
        || react_native_supplies_pod(pod)
        || ctx.installed_pod_names.contains(pod)
        || ctx.pod_target_aliases.contains_key(pod)
        || (pod == "RNWorklets" && !ctx.installed_rn_packages.contains("react-native-worklets"))
    {
        return false;
    }
    !std::iter::once(spec)
        .chain(active_subspecs(spec))
        .flat_map(|s| &s.spm_dependencies)
        .flat_map(|dep| &dep.products)
        .any(|name| name.trim() == pod)
}

fn stage_remote_compat_shims(
    ctx: &BuildContext<'_>,
    remote: &crate::pod_quirks::RemoteSpmProduct,
    deps: &mut PodspecRemoteDeps,
) -> Result<(), XdevError> {
    if let Some((rel_path, content)) = remote.namespaced_header_shim {
        ctx.app_root.write_regenerable_if_changed(
            &ctx.app_root.path().join("Headers").join(rel_path),
            content.as_bytes(),
        )?;
    }
    if let Some((rel_path, content)) = remote.quoted_header_shim {
        ctx.app_root.write_regenerable_if_changed(
            &ctx.app_root
                .path()
                .join("Headers/QuotedCompat")
                .join(rel_path),
            content.as_bytes(),
        )?;
        deps.has_quoted_shims = true;
    }
    if let Some((rel_path, content)) = remote.prefix_header_shim {
        let path = ctx
            .app_root
            .path()
            .join("Headers/QuotedCompat")
            .join(rel_path);
        ctx.app_root
            .write_regenerable_if_changed(&path, content.as_bytes())?;
        if !deps.prefix_headers.contains(&path) {
            deps.prefix_headers.push(path);
        }
    }
    Ok(())
}

fn collect_podspec_remote_deps(
    ctx: &BuildContext<'_>,
    spec_base: &Path,
    spec: &PodSpec,
    out: &mut GeneratedTargetSet,
) -> Result<PodspecRemoteDeps, XdevError> {
    let extra_pods = read_extra_pod_remotes(ctx.project_ios_dir);
    let mut deps = PodspecRemoteDeps {
        clauses: Vec::new(),
        has_quoted_shims: false,
        prefix_headers: Vec::new(),
    };
    let dep_pairs = spec
        .dependencies
        .iter()
        .map(|dep_name| (dep_name, spec.dependency_requirements.get(dep_name)))
        .chain(active_subspecs(spec).flat_map(|sub| {
            sub.dependencies
                .iter()
                .map(move |dep_name| (dep_name, sub.dependency_requirements.get(dep_name)))
        }));
    for (dep_name, dep_reqs) in dep_pairs {
        let pod_base = dep_name.split('/').next().unwrap_or(dep_name).trim();
        if let Some((pkg_clause, prod_clause)) = extra_pods.get(pod_base) {
            pkg_clause.register(&mut out.remote_packages, &mut out.targets);
            push_unique_clause(&mut deps.clauses, prod_clause);
        } else if !ctx.installed_pod_names.contains(pod_base)
            && let Some((source, dependency)) =
                mapped_binary(dep_name, dep_reqs.map_or(&[], Vec::as_slice))
        {
            source.register(&mut out.remote_packages, &mut out.targets);
            push_unique_clause(&mut deps.clauses, &dependency);
        } else if !ctx.installed_pod_names.contains(pod_base)
            && let Some(remote) =
                lookup_remote_spm_product(dep_name).or_else(|| lookup_remote_spm_product(pod_base))
        {
            let pkg_clause = dep_reqs.map_or_else(
                || remote.package_clause.to_owned(),
                |reqs| remote.resolve_package_clause(reqs),
            );
            out.remote_packages.insert(pkg_clause);
            push_unique_clause(&mut deps.clauses, remote.product_clause);
            stage_remote_compat_shims(ctx, &remote, &mut deps)?;
        } else if needs_pod_provider(ctx, spec, pod_base) {
            out.pending_pods.insert(PodRequirement::new(
                &spec.name,
                dep_name,
                dep_reqs.map_or(&[], Vec::as_slice),
            ));
        }
    }
    append_podspec_spm_deps(spec_base, spec, out, &mut deps.clauses)?;
    Ok(deps)
}

fn append_podspec_spm_deps(
    spec_base: &Path,
    spec: &PodSpec,
    out: &mut GeneratedTargetSet,
    clauses: &mut Vec<String>,
) -> Result<(), XdevError> {
    for spm_dep in spec
        .spm_dependencies
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.spm_dependencies.iter()))
    {
        let (package_clause, slug) = render_podspec_spm_package_clause(spec_base, spm_dep)?;
        out.remote_packages.insert(package_clause);
        for product in &spm_dep.products {
            let trimmed = product.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.chars().any(char::is_control) {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!(
                        "spm_dependency product name contains control chars for '{}'",
                        spm_dep.url
                    ),
                ));
            }
            let clause = format!(".product(name: {trimmed:?}, package: {slug:?})");
            push_unique_clause(clauses, &clause);
        }
    }
    Ok(())
}

fn resolve_cxx_interop_public_headers(spec: &PodSpec, all_headers: &[String]) -> Vec<String> {
    if !spec.public_header_files.is_empty() {
        let matched: Vec<String> = all_headers
            .iter()
            .filter(|h| spec.public_header_files.iter().any(|p| matches_glob(h, p)))
            .cloned()
            .collect();
        if !matched.is_empty() {
            return matched;
        }
    }
    let nitrogen_pub: Vec<String> = all_headers
        .iter()
        .filter(|h| h.contains("nitrogen/generated/shared/") || h.ends_with("Swift-Cxx-Bridge.hpp"))
        .cloned()
        .collect();
    if !nitrogen_pub.is_empty() {
        return nitrogen_pub;
    }
    all_headers.to_vec()
}

fn emit_nitro_cxx_and_swift_stages(
    ctx: &BuildContext<'_>,
    stage: &NitroStageConfig<'_>,
    cxx_sources: Vec<String>,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let cxx_target = DerivedPodTarget {
        name: stage.cxx_name.to_owned(),
        kind: DerivedTargetKind::ObjcCxx,
        sources: cxx_sources,
        headers: stage.objc_t.headers.clone(),
        internal_dependencies: Vec::new(),
        isolated_compiler_flags: Vec::new(),
    };
    let cxx_cfg = PodCxxTarget {
        spec_base: stage.spec_base,
        spec: stage.spec,
        extra_flags: stage.merged_c_flags,
        target: &cxx_target,
        deps: stage.base_deps,
        remote_clauses: stage.remote_clauses,
        headers_dir: stage.headers_dir,
        shared_dirs: stage.shared_dirs,
        cxx_public_headers: Some(stage.pub_headers),
    };
    write_objc_podspec_target(ctx, &cxx_cfg, out)?;

    let mut swift_deps = stage.base_deps.to_vec();
    push_unique_dep(&mut swift_deps, stage.cxx_name);
    let mut swift_imports = vec![stage.cxx_name.to_owned()];
    if stage.spec.name != "NitroModules"
        && ctx
            .installed_rn_packages
            .contains("react-native-nitro-modules")
    {
        push_unique_dep(&mut swift_deps, "NitroModules");
        push_unique_dep(&mut swift_imports, "NitroModules");
    }
    let swift_target = DerivedPodTarget {
        name: stage.swift_name.to_owned(),
        kind: DerivedTargetKind::Swift,
        sources: stage.swift_t.sources.clone(),
        headers: Vec::new(),
        internal_dependencies: swift_imports,
        isolated_compiler_flags: Vec::new(),
    };
    emit_podspec_swift_target(
        ctx,
        stage.spec_base,
        stage.spec,
        &swift_target,
        &swift_deps,
        stage.remote_clauses,
        stage.headers_dir,
        stage.pod_resource_files,
        stage.is_expo_module,
        true,
        out,
    )?;

    let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
    let alias = format!("{}-Swift.h", stage.swift_name);
    write_swift_interop_headers(
        ctx.app_root,
        &stage.headers_dir.join("SwiftInterop"),
        &derived.join(&alias),
        std::slice::from_ref(&alias),
        true,
    )
}

fn emit_nitro_registration_stage(
    ctx: &BuildContext<'_>,
    stage: &NitroStageConfig<'_>,
    reg_name: &str,
    reg_sources: Vec<String>,
    out: &mut GeneratedTargetSet,
) -> Result<Vec<String>, XdevError> {
    let mut reg_deps = stage.base_deps.to_vec();
    push_unique_dep(&mut reg_deps, stage.swift_name);
    push_unique_dep(&mut reg_deps, stage.cxx_name);
    if stage.spec.name != "NitroModules"
        && ctx
            .installed_rn_packages
            .contains("react-native-nitro-modules")
    {
        push_unique_dep(&mut reg_deps, "NitroModules");
    }
    let reg_target = DerivedPodTarget {
        name: reg_name.to_owned(),
        kind: DerivedTargetKind::ObjcCxx,
        sources: reg_sources,
        headers: Vec::new(),
        internal_dependencies: Vec::new(),
        isolated_compiler_flags: Vec::new(),
    };
    let reg_cfg = PodCxxTarget {
        spec_base: stage.spec_base,
        spec: stage.spec,
        extra_flags: stage.merged_c_flags,
        target: &reg_target,
        deps: &reg_deps,
        remote_clauses: stage.remote_clauses,
        headers_dir: stage.headers_dir,
        shared_dirs: stage.shared_dirs,
        cxx_public_headers: None,
    };
    write_objc_podspec_target(ctx, &reg_cfg, out)?;
    Ok(vec![stage.swift_name.to_owned(), reg_name.to_owned()])
}

fn split_bridge_emission(
    info: Option<SwiftBridgeEmission>,
) -> (Option<String>, Option<Vec<String>>) {
    match info {
        Some(SwiftBridgeEmission::SeparateModule { name, flags }) => (Some(name), Some(flags)),
        Some(SwiftBridgeEmission::UnderlyingModule { flags }) => (None, Some(flags)),
        None => (None, None),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "emits Swift target from PodSpec fallback under 70 lines"
)]
fn emit_podspec_swift_target(
    ctx: &BuildContext<'_>,
    spec_base: &Path,
    spec: &PodSpec,
    target: &DerivedPodTarget,
    deps: &[String],
    remote_clauses: &[String],
    headers_dir: &Path,
    resource_files: &[PathBuf],
    is_expo_module: bool,
    cxx_interop: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = ctx.app_root.path().join("Sources").join(&target.name);
    let mut swift_flags = base_swift_cc_flags(ctx, headers_dir);
    if is_expo_module {
        swift_flags.extend(ctx.macro_plugin_flags.iter().cloned());
    }
    swift_flags.extend(extract_xcconfig_swift_flags(spec, ctx.configuration));
    if cxx_interop {
        append_cxx_swift_cc_flags(ctx, headers_dir, spec_base, spec, &mut swift_flags)?;
    }
    let (bridge_name, bridge_flags) = split_bridge_emission(write_swift_bridge_if_needed(
        ctx,
        spec_base,
        spec,
        target,
        deps,
        &out.binary_targets,
        &mut swift_flags,
    )?);
    let import_header = build_swift_import_header(
        is_expo_module && target.name != "ExpoModulesCore",
        &target.internal_dependencies,
        bridge_name.as_deref(),
        detect_podspec_react_import(spec_base, target),
    );
    let mut expected_files = BTreeSet::new();
    for rel in &target.sources {
        if is_swift_manifest_file(Path::new(rel)) {
            continue;
        }
        let src = spec_base.join(rel);
        let raw = fs::read_to_string(&src).map_err(|err| XdevError::io(&src, &err))?;
        let adapted = adapt_swift_future_ios_availability(&raw, ctx.darwin_sdk_version);
        let written = ctx.app_root.write_regenerable_if_changed(
            &source_target.join(rel),
            format!("{import_header}{adapted}").as_bytes(),
        )?;
        expected_files.insert(written);
    }
    prune_stale_staged_entries(
        ctx.app_root,
        &source_target,
        &expected_files,
        false,
        &["_XdevResources"],
    )?;
    let resources_clause =
        stage_swift_target_resources(ctx.app_root, &source_target, resource_files)?;
    let interop = if cxx_interop {
        ".interoperabilityMode(.Cxx), "
    } else {
        ""
    };
    let mode = if podspec_swift_is_v6(spec) {
        ".v6"
    } else {
        ".v5"
    };
    out.swift_target_deps
        .insert(target.name.clone(), deps.to_vec());
    if let Some(flags) = bridge_flags {
        out.swift_bridge_flags.insert(target.name.clone(), flags);
    }
    out.targets.push(format!(
        ".target(name: {:?}, dependencies: {}, {resources_clause}swiftSettings: [{interop}.swiftLanguageMode({mode}), .unsafeFlags({})], linkerSettings: {})",
        target.name,
        render_dependency_list(deps, remote_clauses),
        json_array(&swift_flags),
        render_podspec_linker_settings(spec, false),
    ));
    Ok(())
}

fn podspec_swift_is_v6(spec: &PodSpec) -> bool {
    spec.swift_version
        .as_deref()
        .is_some_and(|v| v.trim().starts_with('6'))
}

fn stage_swift_target_resources(
    app_root: &SafeOutputRoot,
    source_target: &Path,
    resource_files: &[PathBuf],
) -> Result<String, XdevError> {
    let entries: Vec<(PathBuf, &'static str)> = resource_files
        .iter()
        .map(|src| (src.clone(), "copy"))
        .collect();
    stage_target_resource_entries(app_root, source_target, &entries)
}

fn stage_spm_target_resources(
    app_root: &SafeOutputRoot,
    pkg_root: &Path,
    source_target: &Path,
    resources: &[SpmResource],
) -> Result<String, XdevError> {
    let entries = collect_spm_target_resource_entries(pkg_root, resources)?;
    stage_target_resource_entries(app_root, source_target, &entries)
}

fn is_safe_relative_resource_pattern(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with('/')
        && !raw.starts_with('\\')
        && !raw.chars().any(char::is_control)
        && !raw.replace('\\', "/").split('/').any(|seg| seg == "..")
}

fn normalize_resource_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !is_safe_relative_resource_pattern(trimmed) {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let mut clean = normalized.as_str();
    while let Some(rest) = clean.strip_prefix("./") {
        clean = rest;
    }
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_owned())
    }
}

fn has_glob_meta(pattern: &str) -> bool {
    pattern.chars().any(|c| matches!(c, '*' | '?' | '{' | '['))
}

fn static_glob_prefix(pattern: &str) -> PathBuf {
    let mut prefix = PathBuf::new();
    for seg in pattern.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if has_glob_meta(seg) {
            break;
        }
        prefix.push(seg);
    }
    prefix
}

fn collect_spm_target_resource_entries(
    pkg_root: &Path,
    resources: &[SpmResource],
) -> Result<Vec<(PathBuf, &'static str)>, XdevError> {
    let mut entries = Vec::new();
    for res in resources {
        let Some(pattern) = normalize_resource_pattern(&res.path) else {
            continue;
        };
        let rule_fn = if res
            .rule
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case("process"))
        {
            "process"
        } else {
            "copy"
        };
        if !has_glob_meta(&pattern) {
            let abs = pkg_root.join(&pattern);
            if abs.is_file() {
                entries.push((abs, rule_fn));
            }
            continue;
        }
        let walk_dir = pkg_root.join(static_glob_prefix(&pattern));
        if !walk_dir.is_dir() {
            continue;
        }
        let mut matched = BTreeSet::new();
        for abs in walk_package_files(&walk_dir)? {
            let Some(rel) = abs
                .strip_prefix(pkg_root)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
            else {
                continue;
            };
            if matches_glob(&rel, &pattern) {
                matched.insert(abs);
            }
        }
        for abs in matched {
            entries.push((abs, rule_fn));
        }
    }
    Ok(entries)
}

fn stage_target_resource_entries(
    app_root: &SafeOutputRoot,
    source_target: &Path,
    entries: &[(PathBuf, &'static str)],
) -> Result<String, XdevError> {
    if entries.is_empty() {
        return Ok(String::new());
    }
    let res_dir = source_target.join("_XdevResources");
    let mut seen_names = BTreeSet::new();
    let mut clauses = Vec::new();
    for (src, rule_fn) in entries {
        if !src.is_file() {
            continue;
        }
        let Some(file_name) = src.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.is_empty() || !seen_names.insert(file_name.to_owned()) {
            continue;
        }
        let bytes = fs::read(src).map_err(|err| XdevError::io(src, &err))?;
        app_root.write_regenerable_if_changed(&res_dir.join(file_name), &bytes)?;
        let res_rel = format!("_XdevResources/{file_name}");
        clauses.push(format!(".{rule_fn}({res_rel:?})"));
    }
    if clauses.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("resources: [{}], ", clauses.join(", ")))
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SwiftImportAccess {
    Implicit,
    Internal,
    Package,
    Public,
    Scoped,
}

fn matches_swift_import_line(line: &str, module: &str) -> Option<SwiftImportAccess> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return None;
    }
    let no_line_comment = trimmed.split_once("//").map_or(trimmed, |(head, _)| head);
    let code = no_line_comment
        .split_once("/*")
        .map_or(no_line_comment, |(head, _)| head)
        .trim();
    let tokens: Vec<&str> = code.split_whitespace().collect();
    let import_idx = tokens.iter().position(|token| *token == "import")?;
    let pre_tokens = tokens.get(..import_idx)?;
    if !pre_tokens.iter().all(|token| {
        token.starts_with('@')
            || matches!(
                *token,
                "open" | "public" | "package" | "internal" | "fileprivate" | "private"
            )
    }) {
        return None;
    }
    let mut after = tokens.get(import_idx + 1..)?;
    if let Some((first, rest)) = after.split_first()
        && matches!(
            *first,
            "typealias" | "struct" | "class" | "enum" | "protocol" | "let" | "var" | "func"
        )
    {
        after = rest;
    }
    let target_module = after.first()?.split('.').next()?.trim_end_matches(';');
    if target_module != module {
        return None;
    }
    if pre_tokens
        .iter()
        .any(|token| matches!(*token, "private" | "fileprivate" | "@_implementationOnly"))
    {
        return Some(SwiftImportAccess::Scoped);
    }
    if pre_tokens
        .iter()
        .any(|token| matches!(*token, "public" | "open"))
    {
        return Some(SwiftImportAccess::Public);
    }
    if pre_tokens.contains(&"package") {
        return Some(SwiftImportAccess::Package);
    }
    if pre_tokens.contains(&"internal") {
        return Some(SwiftImportAccess::Internal);
    }
    Some(SwiftImportAccess::Implicit)
}

fn react_import_clause_for_sources(sources: &[&str]) -> Option<&'static str> {
    let mut best: Option<SwiftImportAccess> = None;
    for src in sources {
        for line in src.lines() {
            let Some(access) = matches_swift_import_line(line, "React") else {
                continue;
            };
            best = Some(match best {
                Some(prev) => prev.max(access),
                None => access,
            });
        }
    }
    match best {
        None | Some(SwiftImportAccess::Implicit) => Some("import React"),
        Some(SwiftImportAccess::Internal) => Some("internal import React"),
        Some(SwiftImportAccess::Package) => Some("package import React"),
        Some(SwiftImportAccess::Public) => Some("public import React"),
        Some(SwiftImportAccess::Scoped) => None,
    }
}

fn detect_react_import_for_paths(paths: &[PathBuf]) -> Option<&'static str> {
    let contents: Vec<String> = paths
        .iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("swift"))
        })
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect();
    let refs: Vec<&str> = contents.iter().map(String::as_str).collect();
    react_import_clause_for_sources(&refs)
}

fn detect_podspec_react_import(
    spec_base: &Path,
    target: &DerivedPodTarget,
) -> Option<&'static str> {
    let paths: Vec<PathBuf> = target
        .sources
        .iter()
        .filter(|rel| !is_swift_manifest_file(Path::new(rel)))
        .map(|rel| spec_base.join(rel))
        .collect();
    detect_react_import_for_paths(&paths)
}

fn build_swift_import_header(
    is_expo_module: bool,
    internal_deps: &[String],
    bridge_name: Option<&str>,
    react_import: Option<&str>,
) -> String {
    let mut imports = vec!["import Foundation".to_owned(), "import UIKit".to_owned()];
    if let Some(react) = react_import {
        imports.push(react.to_owned());
    }
    if is_expo_module {
        imports.push("import ExpoModulesCore".to_owned());
    }
    for local in internal_deps {
        let ident = sanitize_module_ident(local);
        if ident == "React" {
            continue;
        }
        let line = format!("import {ident}");
        if !imports.contains(&line) {
            imports.push(line);
        }
    }
    if let Some(bridge) = bridge_name {
        let line = format!("import {bridge}");
        if !imports.contains(&line) {
            imports.push(line);
        }
    }
    format!("{}\n", imports.join("\n"))
}

fn append_cxx_swift_cc_flags(
    ctx: &BuildContext<'_>,
    headers_dir: &Path,
    spec_base: &Path,
    spec: &PodSpec,
    swift_flags: &mut Vec<String>,
) -> Result<(), XdevError> {
    let codegen_dir = ctx.app_root.path().join("Sources/ReactCodegen");
    let skip_react = format!("-I{}", ctx.header_bridge.react_headers_dir.display());
    let skip_headers = format!("-I{}", headers_dir.display());
    let vfs_path = ctx.header_bridge.vfs_yaml_path.to_string_lossy();
    for flag in base_native_c_flags(ctx, headers_dir, &codegen_dir) {
        if flag == "-ivfsoverlay"
            || flag == vfs_path.as_ref()
            || flag == skip_react
            || flag == skip_headers
        {
            continue;
        }
        swift_flags.push("-Xcc".to_owned());
        swift_flags.push(flag);
    }
    swift_flags.push("-Xcc".to_owned());
    swift_flags.push("-std=c++20".to_owned());
    let mut seen_inc = BTreeSet::new();
    let mut ordered_inc = Vec::new();
    let mut push_inc = |dir: PathBuf| {
        if seen_inc.insert(dir.clone()) {
            ordered_inc.push(dir);
        }
    };
    push_inc(ctx.swift_cpp_include.to_path_buf());
    push_inc(spec_base.to_path_buf());
    for sub in ["cpp", "ios", "nitrogen"] {
        let dir = spec_base.join(sub);
        if dir.is_dir() {
            for inc in collect_header_dirs(&dir)? {
                push_inc(inc);
            }
        }
    }
    for dir in extract_xcconfig_header_search_dirs(spec_base, spec) {
        push_inc(dir);
    }
    for dir in ordered_inc {
        swift_flags.push("-Xcc".to_owned());
        swift_flags.push(format!("-I{}", dir.display()));
    }
    Ok(())
}

fn write_objc_swift_interop_if_mixed(
    ctx: &BuildContext<'_>,
    headers_dir: &Path,
    spec: &PodSpec,
    target: &DerivedPodTarget,
    swift_targets: &BTreeSet<&str>,
) -> Result<(), XdevError> {
    if let Some(swift_dep) = target
        .internal_dependencies
        .iter()
        .find(|d| swift_targets.contains(d.as_str()))
    {
        let swift_interop = headers_dir.join("SwiftInterop");
        let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
        let pod_mod = spec.name.replace('-', "_");
        let mut aliases = vec![
            format!("{pod_mod}-Swift.h"),
            format!("{pod_mod}/{pod_mod}-Swift.h"),
        ];
        if let Some(mod_name) = podspec_module_name(spec)
            && mod_name != pod_mod
        {
            aliases.push(format!("{mod_name}-Swift.h"));
            aliases.push(format!("{mod_name}/{mod_name}-Swift.h"));
        }
        write_swift_interop_headers(
            ctx.app_root,
            &swift_interop,
            &derived.join(format!("{swift_dep}-Swift.h")),
            &aliases,
            false,
        )?;
    }
    Ok(())
}

fn emit_podspec_asm_target(
    app_root: &SafeOutputRoot,
    spec_base: &Path,
    target: &DerivedPodTarget,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = app_root.path().join("Sources").join(&target.name);
    let inc = source_target.join("include");
    app_root.open_subdir(&inc)?;
    for rel in &target.sources {
        let src = spec_base.join(rel);
        let raw = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
        app_root.write_regenerable_if_changed(&source_target.join("native").join(rel), &raw)?;
    }
    out.targets.push(format!(
        ".target(name: {:?}, sources: [\"native\"], publicHeadersPath: \"include\")",
        target.name
    ));
    Ok(())
}

struct PodCxxTarget<'a> {
    spec_base: &'a Path,
    spec: &'a PodSpec,
    extra_flags: &'a [String],
    target: &'a DerivedPodTarget,
    deps: &'a [String],
    remote_clauses: &'a [String],
    headers_dir: &'a Path,
    shared_dirs: &'a [PathBuf],
    cxx_public_headers: Option<&'a [String]>,
}

fn is_podspec_project_header(spec: &PodSpec, rel: &str) -> bool {
    spec.project_header_files
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.project_header_files.iter()))
        .any(|pat| matches_glob(rel, pat))
}

fn stage_podspec_header_link(
    app_root: &SafeOutputRoot,
    spec: &PodSpec,
    src: &Path,
    source_target: &Path,
    include_dir: &Path,
    rel: &str,
) -> Result<Vec<PathBuf>, XdevError> {
    if is_podspec_project_header(spec, rel) {
        #[cfg(unix)]
        {
            return Ok(vec![
                app_root.link_readonly(src, &source_target.join("native").join(rel))?,
            ]);
        }
        #[cfg(not(unix))]
        {
            let _ = (app_root, src, source_target, include_dir, rel);
            return Ok(Vec::new());
        }
    }
    link_header_with_flat_alias(app_root, src, source_target, include_dir, Path::new(rel))
}

fn strip_force_objcxx_flag(flags: &[String]) -> (Vec<String>, bool) {
    let mut kept = Vec::with_capacity(flags.len());
    let mut force_objcxx = false;
    let mut idx = 0usize;
    while idx < flags.len() {
        let is_pair = flags.get(idx).is_some_and(|f| f == "-x")
            && flags
                .get(idx.saturating_add(1))
                .is_some_and(|lang| lang.eq_ignore_ascii_case("objective-c++"));
        if is_pair {
            force_objcxx = true;
            idx = idx.saturating_add(2);
            continue;
        }
        if let Some(flag) = flags.get(idx) {
            kept.push(flag.clone());
        }
        idx = idx.saturating_add(1);
    }
    (kept, force_objcxx)
}

fn stage_objc_podspec_files(
    app_root: &SafeOutputRoot,
    cfg: &PodCxxTarget<'_>,
    source_target: &Path,
    include_dir: &Path,
    force_objcxx: bool,
) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>), XdevError> {
    let mut header_dirs = BTreeSet::new();
    let mut expected_files = BTreeSet::new();
    for rel in &cfg.target.headers {
        let src = cfg.spec_base.join(rel);
        if let Some(parent) = src.parent() {
            header_dirs.insert(parent.to_path_buf());
        }
        expected_files.extend(stage_podspec_header_link(
            app_root,
            cfg.spec,
            &src,
            source_target,
            include_dir,
            rel,
        )?);
    }
    for rel in &cfg.target.sources {
        let src = cfg.spec_base.join(rel);
        let stub = render_staged_c_source(&src, &mut header_dirs)?;
        let staged_rel = if force_objcxx && has_ext(&src, "m") {
            Path::new(rel).with_extension("mm")
        } else {
            PathBuf::from(rel)
        };
        expected_files.insert(
            app_root.write_regenerable_if_changed(
                &source_target.join("native").join(staged_rel),
                &stub,
            )?,
        );
    }
    filter_excluded_header_dirs(cfg.spec, cfg.spec_base, source_target, &mut header_dirs);
    Ok((header_dirs, expected_files))
}

/// A raw `-I` path can make an excluded umbrella header visible to `__has_include`.
/// Search the target's staged siblings for directories with header exclusions.
fn filter_excluded_header_dirs(
    spec: &PodSpec,
    spec_base: &Path,
    source_target: &Path,
    dirs: &mut BTreeSet<PathBuf>,
) {
    let exclusions = std::iter::once(spec)
        .chain(active_subspecs(spec))
        .flat_map(|pod| &pod.exclude_files);
    for pattern in exclusions {
        let path = Path::new(pattern);
        if !has_ext(path, "h") && !has_ext(path, "hpp") {
            continue;
        }
        if let Some(parent) = path.parent()
            && parent.components().all(|c| {
                matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            })
            && dirs.remove(&spec_base.join(parent))
        {
            dirs.insert(source_target.join("native").join(parent));
        }
    }
}

fn write_objc_podspec_target(
    ctx: &BuildContext<'_>,
    cfg: &PodCxxTarget<'_>,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = ctx.app_root.path().join("Sources").join(&cfg.target.name);
    let include_dir = source_target.join("include");
    let (stripped_extra, force_objcxx) = if cfg.target.isolated_compiler_flags.is_empty() {
        (cfg.extra_flags.to_vec(), false)
    } else {
        strip_force_objcxx_flag(cfg.extra_flags)
    };
    let (header_dirs, mut expected_files) = stage_objc_podspec_files(
        ctx.app_root,
        cfg,
        &source_target,
        &include_dir,
        force_objcxx,
    )?;
    let header_alias = cfg
        .spec
        .header_dir
        .as_deref()
        .filter(|h| {
            !h.is_empty() && !h.contains('/') && !h.contains('\\') && *h != "." && *h != ".."
        })
        .unwrap_or(&cfg.spec.name);
    let mapped_top_dirs = stage_podspec_header_mappings(ctx.app_root, cfg, header_alias)?;
    let skip_header_alias =
        mapped_top_dirs.contains(header_alias) || !cfg.target.isolated_compiler_flags.is_empty();
    expected_files.extend(write_pod_cxx_modulemap(
        ctx.app_root,
        cfg,
        &include_dir,
        header_alias,
        skip_header_alias,
    )?);
    prune_stale_staged_entries(
        ctx.app_root,
        &source_target.join("native"),
        &expected_files,
        true,
        &[],
    )?;
    prune_stale_staged_entries(ctx.app_root, &include_dir, &expected_files, true, &[])?;

    let stripped_cfg = PodCxxTarget {
        spec_base: cfg.spec_base,
        spec: cfg.spec,
        extra_flags: &stripped_extra,
        target: cfg.target,
        deps: cfg.deps,
        remote_clauses: cfg.remote_clauses,
        headers_dir: cfg.headers_dir,
        shared_dirs: cfg.shared_dirs,
        cxx_public_headers: cfg.cxx_public_headers,
    };
    let (c_flags, cxx_flags) = assemble_objc_podspec_flags(ctx, &stripped_cfg, header_dirs);
    let deps_clause = render_dependency_list(cfg.deps, cfg.remote_clauses);

    out.targets.push(format!(
        ".target(name: {:?}, dependencies: {deps_clause}, sources: [\"native\"], publicHeadersPath: \"include\", cSettings: [.unsafeFlags({})], cxxSettings: [.unsafeFlags({})], linkerSettings: {})",
        cfg.target.name,
        json_array(&c_flags),
        json_array(&cxx_flags),
        render_podspec_linker_settings(cfg.spec, true),
    ));
    Ok(())
}

fn normalize_safe_header_dir(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return None;
    }
    let path = Path::new(trimmed);
    if !path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn resolve_mapped_header_subpath<'a>(rel: &'a str, map_dir: Option<&str>) -> Option<&'a Path> {
    let Some(raw_md) = map_dir else {
        return Path::new(rel).file_name().map(Path::new);
    };
    let md_owned = raw_md.trim().replace('\\', "/");
    let md = md_owned
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    if md.is_empty() || md == "." {
        return Some(Path::new(rel));
    }
    let prefix = format!("{md}/");
    if let Some(stripped) = rel.strip_prefix(&prefix) {
        return Some(Path::new(stripped));
    }
    Path::new(rel).file_name().map(Path::new)
}

fn stage_podspec_header_mappings(
    app_root: &SafeOutputRoot,
    cfg: &PodCxxTarget<'_>,
    header_alias: &str,
) -> Result<BTreeSet<String>, XdevError> {
    let mut mapped_top_dirs = BTreeSet::new();
    for (is_root, entry) in
        std::iter::once((true, cfg.spec)).chain(active_subspecs(cfg.spec).map(|sub| (false, sub)))
    {
        if is_root && entry.header_mappings_dir.is_none() {
            continue;
        }
        if !is_root && entry.header_dir.is_none() && entry.header_mappings_dir.is_none() {
            continue;
        }
        let hdr_dir_raw = entry
            .header_dir
            .as_deref()
            .or(cfg.spec.header_dir.as_deref())
            .unwrap_or(cfg.spec.name.as_str());
        let Some(hdr_dir_rel) = normalize_safe_header_dir(hdr_dir_raw) else {
            continue;
        };
        if !is_root && entry.header_mappings_dir.is_none() && hdr_dir_rel == header_alias {
            continue;
        }
        let matched: Vec<&str> = cfg
            .target
            .headers
            .iter()
            .map(String::as_str)
            .filter(|rel| {
                entry.source_files.iter().any(|g| matches_glob(rel, g))
                    && !entry
                        .exclude_files
                        .iter()
                        .any(|g| matches_podspec_exclude(rel, g))
            })
            .collect();
        if matched.is_empty() {
            continue;
        }
        let Some(first_seg) = Path::new(&hdr_dir_rel)
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
        else {
            continue;
        };
        let top_path = cfg.headers_dir.join(first_seg);
        if fs::symlink_metadata(&top_path).is_ok_and(|m| m.file_type().is_symlink())
            && top_path.starts_with(app_root.path())
        {
            fs::remove_file(&top_path).map_err(|err| XdevError::io(&top_path, &err))?;
        }
        mapped_top_dirs.insert(first_seg.to_owned());
        #[cfg(unix)]
        for rel in matched {
            if let Some(subpath) =
                resolve_mapped_header_subpath(rel, entry.header_mappings_dir.as_deref())
            {
                app_root.link_readonly(
                    &cfg.spec_base.join(rel),
                    &cfg.headers_dir.join(&hdr_dir_rel).join(subpath),
                )?;
            }
        }
        #[cfg(not(unix))]
        let _ = matched;
    }
    Ok(mapped_top_dirs)
}

fn resolve_forwarding_source_path(src: &Path) -> Result<PathBuf, XdevError> {
    let abs = if src.is_absolute() {
        src.to_path_buf()
    } else {
        fs::canonicalize(src).map_err(|err| XdevError::io(src, &err))?
    };
    if abs.to_string_lossy().chars().any(char::is_control) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("source path contains control characters: {}", src.display()),
        ));
    }
    Ok(abs)
}

fn adapt_objcxx_constexpr_objc_literals(raw: &str) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        let code = line.split("//").next().unwrap_or(line);
        let trimmed = code.trim_start();
        let is_objc_constexpr = trimmed.starts_with("static constexpr ")
            && code
                .split_once('=')
                .is_some_and(|(_, rhs)| rhs.trim_start().starts_with('@'));
        if is_objc_constexpr {
            out.push_str(&line.replacen("static constexpr ", "static const ", 1));
            changed = true;
        } else {
            out.push_str(line);
        }
    }
    changed.then_some(out)
}

fn render_staged_c_source(
    src: &Path,
    header_dirs: &mut BTreeSet<PathBuf>,
) -> Result<Vec<u8>, XdevError> {
    if has_ext(src, "mm")
        && let Ok(raw) = fs::read_to_string(src)
        && let Some(adapted) = adapt_objcxx_constexpr_objc_literals(&raw)
    {
        if let Some(parent) = src.parent() {
            header_dirs.insert(parent.to_path_buf());
        }
        return Ok(adapted.into_bytes());
    }
    render_c_include_forwarding_stub(src)
}

fn render_c_include_forwarding_stub(src: &Path) -> Result<Vec<u8>, XdevError> {
    let meta = fs::metadata(src).map_err(|err| XdevError::io(src, &err))?;
    if !meta.is_file() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("expected regular source file: {}", src.display()),
        ));
    }
    let abs = resolve_forwarding_source_path(src)?;
    let quoted = serde_json::to_string(&abs.to_string_lossy().as_ref()).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed to quote source path {}: {err}", abs.display()),
        )
    })?;
    Ok(format!("#include {quoted}\n").into_bytes())
}

fn assemble_objc_podspec_flags(
    ctx: &BuildContext<'_>,
    cfg: &PodCxxTarget<'_>,
    mut header_dirs: BTreeSet<PathBuf>,
) -> (Vec<String>, Vec<String>) {
    for dir in extract_xcconfig_header_search_dirs(cfg.spec_base, cfg.spec) {
        header_dirs.insert(dir);
    }
    let codegen_dir = ctx.app_root.path().join("Sources/ReactCodegen");
    let mut c_flags = base_native_c_flags(ctx, cfg.headers_dir, &codegen_dir);
    for dir in cfg.shared_dirs {
        c_flags.push(format!("-I{}", dir.display()));
    }
    for dir in header_dirs {
        c_flags.push(format!("-I{}", dir.display()));
    }
    c_flags.push("-include".to_owned());
    c_flags.push(
        ctx.app_root
            .path()
            .join("ExpoPrefix.h")
            .to_string_lossy()
            .into_owned(),
    );
    c_flags.extend(cfg.extra_flags.iter().cloned());
    let mut cxx_flags = c_flags.clone();
    cxx_flags.extend(extract_xcconfig_cxx_flags(cfg.spec, ctx.configuration));
    if let Some(c_std) = extract_xcconfig_c_standard(cfg.spec) {
        c_flags.push(format!("-std={c_std}"));
    }
    cxx_flags.push("-std=c++20".to_owned());
    (c_flags, cxx_flags)
}

fn write_objc_umbrella_modulemap(
    app_root: &SafeOutputRoot,
    spec_base: &Path,
    include_dir: &Path,
    mod_name: &str,
    headers: &[String],
) -> Result<Vec<PathBuf>, XdevError> {
    let mut importable_rels = BTreeSet::new();
    for rel in headers {
        let is_c_header = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("h"));
        if is_c_header
            && let Ok(text) = fs::read_to_string(spec_base.join(rel))
            && is_swift_importable_objc_header(&text)
        {
            importable_rels.insert(rel.as_str());
        }
    }
    if importable_rels.is_empty() {
        return Ok(Vec::new());
    }
    let umbrella_name = format!("{mod_name}_Umbrella.h");
    let mut header_body = concat!(
        "#pragma once\n",
        "#ifdef __OBJC__\n",
        "#import <Foundation/Foundation.h>\n",
        "#import <UIKit/UIKit.h>\n",
        "#endif\n",
    )
    .to_owned();
    for rel in &importable_rels {
        let quoted = serde_json::to_string(rel).unwrap_or_else(|_| format!("{rel:?}"));
        header_body.push_str("#import ");
        header_body.push_str(&quoted);
        header_body.push('\n');
    }
    let umbrella = app_root
        .write_regenerable_if_changed(&include_dir.join(&umbrella_name), header_body.as_bytes())?;
    let modmap =
        format!("module {mod_name} {{\n  umbrella header {umbrella_name:?}\n  export *\n}}\n");
    let modulemap = app_root
        .write_regenerable_if_changed(&include_dir.join("module.modulemap"), modmap.as_bytes())?;
    Ok(vec![umbrella, modulemap])
}

fn write_cxx_public_headers_modulemap(
    app_root: &SafeOutputRoot,
    include_dir: &Path,
    mod_name: &str,
    pub_headers: &[String],
) -> Result<PathBuf, XdevError> {
    let mut header_names = BTreeSet::new();
    for rel in pub_headers {
        if let Some(base) = Path::new(rel).file_name().and_then(|s| s.to_str()) {
            header_names.insert(base.to_owned());
        }
    }
    let mut body = format!("module {mod_name} {{\n  requires cplusplus\n");
    if header_names.is_empty() {
        body.push_str("  umbrella \".\"\n");
    } else {
        for base in &header_names {
            body.push_str("  header ");
            body.push_str(&serde_json::to_string(base).unwrap_or_else(|_| format!("{base:?}")));
            body.push('\n');
        }
    }
    body.push_str("  export *\n}\n");
    app_root.write_regenerable_if_changed(&include_dir.join("module.modulemap"), body.as_bytes())
}

fn write_pod_cxx_modulemap(
    app_root: &SafeOutputRoot,
    cfg: &PodCxxTarget<'_>,
    include_dir: &Path,
    header_alias: &str,
    skip_header_alias: bool,
) -> Result<Vec<PathBuf>, XdevError> {
    let mod_name = sanitize_module_ident(&cfg.target.name);
    let public_headers: Vec<String> = cfg
        .target
        .headers
        .iter()
        .filter(|rel| !is_podspec_project_header(cfg.spec, rel))
        .cloned()
        .collect();
    let mut written = Vec::new();
    if let Some(pub_headers) = cfg.cxx_public_headers {
        written.push(write_cxx_public_headers_modulemap(
            app_root,
            include_dir,
            &mod_name,
            pub_headers,
        )?);
    } else if cfg.target.name.ends_with("_ObjC")
        && cfg
            .target
            .name
            .strip_suffix("_ObjC")
            .is_some_and(|base| cfg.target.internal_dependencies.iter().any(|d| d == base))
    {
        let body = format!("module {mod_name} {{\n  export *\n}}\n");
        written.push(app_root.write_regenerable_if_changed(
            &include_dir.join("module.modulemap"),
            body.as_bytes(),
        )?);
    } else if cfg.target.name.ends_with("_ObjC") && !public_headers.is_empty() {
        written = write_objc_umbrella_modulemap(
            app_root,
            cfg.spec_base,
            include_dir,
            &mod_name,
            &public_headers,
        )?;
        let header_rels: BTreeSet<String> = public_headers.iter().cloned().collect();
        if written.is_empty() {
            written = write_c_family_modulemap(
                app_root,
                include_dir,
                &cfg.target.name,
                CModuleMapMode::ObjC,
                &[],
                &header_rels,
            )?;
        }
    } else {
        let header_rels: BTreeSet<String> = public_headers.iter().cloned().collect();
        written = write_c_family_modulemap(
            app_root,
            include_dir,
            &cfg.target.name,
            CModuleMapMode::ObjC,
            &[],
            &header_rels,
        )?;
    }
    let alias_dst = cfg.headers_dir.join(header_alias);
    if !skip_header_alias
        && (!alias_dst.exists() || (!public_headers.is_empty() && alias_dst.is_symlink()))
    {
        app_root.link_readonly(include_dir, &alias_dst)?;
    }
    Ok(written)
}

fn is_swift_bridge_header_visible(spec: &PodSpec, rel: &str) -> bool {
    let is_h = Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("h"));
    if !is_h {
        return false;
    }
    let is_private = spec
        .private_header_files
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.private_header_files.iter()))
        .any(|pat| matches_glob(rel, pat));
    if is_private || is_podspec_project_header(spec, rel) {
        return false;
    }
    let public_globs: Vec<&String> = spec
        .public_header_files
        .iter()
        .chain(active_subspecs(spec).flat_map(|sub| sub.public_header_files.iter()))
        .collect();
    if public_globs.is_empty() {
        return true;
    }
    public_globs.iter().any(|pat| matches_glob(rel, pat))
}

enum SwiftBridgeEmission {
    SeparateModule { name: String, flags: Vec<String> },
    UnderlyingModule { flags: Vec<String> },
}

fn collect_bridge_swift_dep_modulemaps(
    derived_dir: &Path,
    header_texts: &[&str],
    deps: &[String],
    binary_targets: &BTreeMap<String, PathBuf>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut flags = Vec::new();
    for dep in deps {
        if !seen.insert(dep.as_str())
            || !is_valid_swift_module_ident(dep)
            || binary_targets.contains_key(dep.as_str())
            || matches!(
                dep.as_str(),
                "React"
                    | "ReactNativeDependencies"
                    | "hermes"
                    | "hermesvm"
                    | "ExpoModulesCore"
                    | "ExpoModulesJSI"
                    | "ExpoModulesWorklets"
                    | "ReactAppDependencyProvider"
                    | "ReactCodegen"
            )
        {
            continue;
        }
        let swift_hdr = format!("{dep}-Swift.h");
        let referenced = header_texts.iter().any(|text| {
            text.contains(&swift_hdr)
                || text.lines().any(|line| {
                    let code = line.split("//").next().unwrap_or(line).trim();
                    code.strip_prefix("@import ")
                        .and_then(|rest| rest.strip_suffix(';'))
                        .is_some_and(|m| m.trim() == dep)
                })
        });
        if referenced {
            flags.push("-Xcc".to_owned());
            flags.push(format!(
                "-fmodule-map-file={}",
                derived_dir.join(format!("{dep}.modulemap")).display()
            ));
        }
    }
    flags
}

fn collect_forward_class_idents(header_texts: &[&str]) -> BTreeSet<String> {
    let mut idents = BTreeSet::new();
    for text in header_texts {
        for raw_line in text.lines() {
            let line = raw_line.split("//").next().unwrap_or(raw_line).trim();
            let Some(rest) = line.strip_prefix("@class ") else {
                continue;
            };
            let Some(list) = rest.split(';').next() else {
                continue;
            };
            for part in list.split(',') {
                let ident = part.trim();
                if is_valid_swift_module_ident(ident) {
                    idents.insert(ident.to_owned());
                }
            }
        }
    }
    idents
}

fn has_same_target_swift_forward_decl(
    spec_base: &Path,
    header_texts: &[&str],
    swift_sources: &[String],
) -> bool {
    let idents = collect_forward_class_idents(header_texts);
    if idents.is_empty() {
        return false;
    }
    for rel in swift_sources {
        let Ok(text) = fs::read_to_string(spec_base.join(rel)) else {
            continue;
        };
        if idents.iter().any(|ident| {
            text.contains(&format!("class {ident}")) || text.contains(&format!("@objc({ident})"))
        }) {
            return true;
        }
    }
    false
}

fn adapt_swift_future_ios_availability<'a>(
    raw: &'a str,
    sdk_version: Option<&str>,
) -> Cow<'a, str> {
    crate::swift_sdk_compat::adapt_swift_source_for_sdk(raw, sdk_version, None)
}

fn detect_bridge_react_module_imports(
    layout: ReactHeaderLayout,
    deps: &[String],
    header_texts: &[&str],
) -> Vec<&'static str> {
    if !matches!(
        layout,
        ReactHeaderLayout::SynthesizedVfs | ReactHeaderLayout::LegacyVfsTemplate
    ) || !deps.iter().any(|d| d == "React")
    {
        return Vec::new();
    }
    let needs_app_delegate = header_texts.iter().any(|text| {
        text.contains("<React_RCTAppDelegate/")
            || text.contains("\"React_RCTAppDelegate/")
            || text.contains("<React-RCTAppDelegate/")
            || text.contains("\"React-RCTAppDelegate/")
    });
    let needs_react = needs_app_delegate
        || header_texts
            .iter()
            .any(|text| text.contains("<React/") || text.contains("\"React/"));
    let mut modules = Vec::new();
    if needs_react {
        modules.push("React");
    }
    if needs_app_delegate {
        modules.push("React_RCTAppDelegate");
    }
    modules
}

fn write_bridge_react_prelude_if_needed(
    app_root: &SafeOutputRoot,
    module_name: &str,
    react_modules: &[&str],
) -> Result<Option<PathBuf>, XdevError> {
    if react_modules.is_empty() {
        return Ok(None);
    }
    let prelude_path = app_root
        .path()
        .join("Bridges")
        .join(format!("{module_name}-ReactImports.h"));
    let mut body = String::from("#if defined(__OBJC__) && __has_feature(modules)\n");
    for module in react_modules {
        body.push_str("@import ");
        body.push_str(module);
        body.push_str(";\n");
    }
    body.push_str("#endif\n");
    app_root.write_regenerable_if_changed(&prelude_path, body.as_bytes())?;
    Ok(Some(prelude_path))
}

fn write_bridge_modulemap(
    app_root: &SafeOutputRoot,
    module_name: &str,
    headers: &[PathBuf],
) -> Result<PathBuf, XdevError> {
    let map_path = app_root
        .path()
        .join("Bridges")
        .join(format!("{module_name}.modulemap"));
    let mut body = format!("module {module_name} {{\n");
    for header in headers {
        let quoted = serde_json::to_string(&header.to_string_lossy())
            .unwrap_or_else(|_| format!("\"{}\"", header.display()));
        body.push_str("  header ");
        body.push_str(&quoted);
        body.push('\n');
    }
    body.push_str("  export *\n}\n");
    app_root.write_regenerable_if_changed(&map_path, body.as_bytes())?;
    Ok(map_path)
}

fn collect_bridge_include_dirs(
    spec_base: &Path,
    spec: &PodSpec,
    headers: &[String],
) -> BTreeSet<PathBuf> {
    let mut include_dirs = BTreeSet::new();
    include_dirs.insert(spec_base.to_path_buf());
    for rel in headers {
        if let Some(parent) = spec_base.join(rel).parent() {
            include_dirs.insert(parent.to_path_buf());
        }
    }
    include_dirs.extend(extract_xcconfig_header_search_dirs(spec_base, spec));
    include_dirs
}

fn is_swift_objc_incompatible_c_flag(flag: &str) -> bool {
    flag == "-DRCT_NEW_ARCH_ENABLED"
        || flag.starts_with("-DRCT_NEW_ARCH_ENABLED=")
        || flag == "-DRN_FABRIC_ENABLED"
        || flag.starts_with("-DRN_FABRIC_ENABLED=")
}

fn write_swift_bridge_if_needed(
    ctx: &BuildContext<'_>,
    spec_base: &Path,
    spec: &PodSpec,
    target: &DerivedPodTarget,
    deps: &[String],
    binary_targets: &BTreeMap<String, PathBuf>,
    swift_flags: &mut Vec<String>,
) -> Result<Option<SwiftBridgeEmission>, XdevError> {
    let mut importable = Vec::new();
    for rel in &target.headers {
        if !is_swift_bridge_header_visible(spec, rel) {
            continue;
        }
        let abs = spec_base.join(rel);
        if let Ok(text) = fs::read_to_string(&abs)
            && !header_imports_own_swift_header(&text, spec, &target.name)
            && is_swift_importable_objc_header(&text)
        {
            importable.push((abs, text));
        }
    }
    if importable.is_empty() {
        return Ok(None);
    }
    let header_texts: Vec<&str> = importable.iter().map(|(_, t)| t.as_str()).collect();
    let use_underlying = is_valid_swift_module_ident(&target.name)
        && has_same_target_swift_forward_decl(spec_base, &header_texts, &target.sources);
    let module_name = if use_underlying {
        target.name.clone()
    } else {
        format!("{}_Bridge", sanitize_module_ident(&target.name))
    };
    let mut header_paths: Vec<PathBuf> = importable.iter().map(|(abs, _)| abs.clone()).collect();
    let react_modules =
        detect_bridge_react_module_imports(ctx.header_bridge.layout, deps, &header_texts);
    if let Some(prelude) =
        write_bridge_react_prelude_if_needed(ctx.app_root, &module_name, &react_modules)?
    {
        header_paths.insert(0, prelude);
    }
    let map_path = write_bridge_modulemap(ctx.app_root, &module_name, &header_paths)?;
    let mut bridge_flags = Vec::new();
    for dir in collect_bridge_include_dirs(spec_base, spec, &target.headers) {
        bridge_flags.push("-Xcc".to_owned());
        bridge_flags.push(format!("-I{}", dir.display()));
    }
    for flag in extract_xcconfig_c_flags(spec, ctx.configuration) {
        if is_swift_objc_incompatible_c_flag(&flag) {
            continue;
        }
        bridge_flags.push("-Xcc".to_owned());
        bridge_flags.push(flag);
    }
    bridge_flags.push("-Xcc".to_owned());
    bridge_flags.push(format!("-fmodule-map-file={}", map_path.display()));
    let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
    bridge_flags.extend(collect_bridge_swift_dep_modulemaps(
        &derived,
        &header_texts,
        deps,
        binary_targets,
    ));
    if use_underlying {
        swift_flags.push("-import-underlying-module".to_owned());
    }
    swift_flags.extend(bridge_flags.iter().cloned());
    if use_underlying {
        Ok(Some(SwiftBridgeEmission::UnderlyingModule {
            flags: bridge_flags,
        }))
    } else {
        Ok(Some(SwiftBridgeEmission::SeparateModule {
            name: module_name,
            flags: bridge_flags,
        }))
    }
}

/// Propagates `<Dep>_Bridge` `-Xcc` search/modulemap flags transitively across Swift targets
/// and onto `app_swift_flags` so explicit-module builds resolve upstream Swift bridge modules.
pub fn propagate_swift_bridge_flags(merged: &mut GeneratedTargetSet) {
    if merged.swift_bridge_flags.is_empty() {
        return;
    }
    for snippet in &mut merged.targets {
        let Some(name) = extract_target_name(snippet) else {
            continue;
        };
        let Some(deps) = merged.swift_target_deps.get(&name) else {
            continue;
        };
        let extra = collect_transitive_bridge_flags(
            deps,
            &merged.swift_target_deps,
            &merged.swift_bridge_flags,
            Some(&name),
        );
        if !extra.is_empty() {
            splice_target_swift_flags(snippet, &extra);
        }
    }
    let app_extra = collect_transitive_bridge_flags(
        &merged.app_dependencies,
        &merged.swift_target_deps,
        &merged.swift_bridge_flags,
        None,
    );
    strip_conflicting_derived_modulemaps(&mut merged.app_swift_flags, &app_extra);
    append_unique_xcc_flags(&mut merged.app_swift_flags, &app_extra);
}

fn bridge_modulemap_names(extra: &[String]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for arg in extra {
        if let Some(path) = arg.strip_prefix("-fmodule-map-file=")
            && path.contains("/Bridges/")
            && let Some(file_name) = Path::new(path).file_name().and_then(|n| n.to_str())
        {
            names.insert(file_name.to_owned());
        }
    }
    names
}

fn strip_conflicting_derived_modulemaps(flags: &mut Vec<String>, extra: &[String]) {
    let bridge_names = bridge_modulemap_names(extra);
    if bridge_names.is_empty() {
        return;
    }
    let mut kept = Vec::with_capacity(flags.len());
    let mut iter = flags.drain(..);
    while let Some(flag) = iter.next() {
        if flag == "-Xcc" {
            let Some(arg) = iter.next() else {
                kept.push(flag);
                break;
            };
            let is_conflicting = arg.strip_prefix("-fmodule-map-file=").is_some_and(|path| {
                path.contains("/GeneratedModuleMaps-")
                    && Path::new(path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| bridge_names.contains(name))
            });
            if !is_conflicting {
                kept.push(flag);
                kept.push(arg);
            }
        } else {
            kept.push(flag);
        }
    }
    drop(iter);
    *flags = kept;
}

fn collect_transitive_bridge_flags(
    roots: &[String],
    target_deps: &BTreeMap<String, Vec<String>>,
    bridge_flags: &BTreeMap<String, Vec<String>>,
    exclude_self: Option<&str>,
) -> Vec<String> {
    let mut queue: VecDeque<&str> = roots.iter().map(String::as_str).collect();
    let mut visited = BTreeSet::new();
    let mut out = Vec::new();
    while let Some(dep) = queue.pop_front() {
        if !visited.insert(dep) {
            continue;
        }
        if exclude_self != Some(dep)
            && let Some(flags) = bridge_flags.get(dep)
        {
            append_unique_xcc_flags(&mut out, flags);
        }
        if let Some(sub_deps) = target_deps.get(dep) {
            for sub in sub_deps {
                if !visited.contains(sub.as_str()) {
                    queue.push_back(sub.as_str());
                }
            }
        }
    }
    out
}

fn has_xcc_arg(flags: &[String], target: &str) -> bool {
    let mut iter = flags.iter();
    while let Some(flag) = iter.next() {
        if flag == "-Xcc" && iter.next().is_some_and(|arg| arg == target) {
            return true;
        }
    }
    false
}

fn append_unique_xcc_flags(dest: &mut Vec<String>, extra: &[String]) {
    let mut iter = extra.iter();
    while let Some(flag) = iter.next() {
        if flag == "-Xcc" {
            if let Some(arg) = iter.next()
                && !has_xcc_arg(dest, arg)
            {
                dest.push("-Xcc".to_owned());
                dest.push(arg.clone());
            }
        } else if !dest.iter().any(|existing| existing == flag) {
            dest.push(flag.clone());
        }
    }
}

fn extract_target_name(snippet: &str) -> Option<String> {
    let rest = snippet.strip_prefix(".target(name: ")?;
    let (raw_name, _) = rest.split_once(", dependencies:")?;
    serde_json::from_str(raw_name).ok()
}

fn splice_target_swift_flags(snippet: &mut String, extra: &[String]) {
    let Some((before_settings, after_settings)) = snippet.split_once("swiftSettings: [") else {
        return;
    };
    let Some((settings_prefix, after_unsafe)) = after_settings.split_once(".unsafeFlags(") else {
        return;
    };
    let mut stream = serde_json::Deserializer::from_str(after_unsafe).into_iter::<Vec<String>>();
    let Some(Ok(mut flags)) = stream.next() else {
        return;
    };
    let Some(rest) = after_unsafe
        .get(stream.byte_offset()..)
        .and_then(|tail| tail.strip_prefix(')'))
    else {
        return;
    };
    strip_conflicting_derived_modulemaps(&mut flags, extra);
    append_unique_xcc_flags(&mut flags, extra);
    *snippet = format!(
        "{before_settings}swiftSettings: [{settings_prefix}.unsafeFlags({}){rest}",
        json_array(&flags),
    );
}

fn header_imports_own_swift_header(text: &str, spec: &PodSpec, target_name: &str) -> bool {
    let mut candidates = vec![spec.name.as_str(), target_name];
    let spec_mod = spec.name.replace('-', "_");
    let target_mod = target_name.replace('-', "_");
    candidates.push(spec_mod.as_str());
    candidates.push(target_mod.as_str());
    if let Some(mod_name) = podspec_module_name(spec) {
        candidates.push(mod_name);
    }
    text.lines().any(|raw| {
        let code = raw.split("//").next().unwrap_or(raw).trim();
        (code.starts_with("#import") || code.starts_with("#include"))
            && candidates
                .iter()
                .any(|name| code.contains(&format!("{name}-Swift.h")))
    })
}

fn append_remote_product_clauses(
    target: &SpmTarget,
    spm_pkg_map: &BTreeMap<String, Option<String>>,
    ctx: &BuildContext<'_>,
    out: &mut GeneratedTargetSet,
    remote_clauses: &mut Vec<String>,
) {
    let extra = std::cell::LazyCell::new(|| read_extra_pod_remotes(ctx.project_ios_dir));
    for prod in &target.products {
        match spm_pkg_map.get(prod) {
            Some(Some(pkg_slug)) => {
                let clause = format!(".product(name: {prod:?}, package: {pkg_slug:?})");
                push_unique_clause(remote_clauses, &clause);
            }
            Some(None) => {}
            None => {
                if let Some((source, product)) = extra.get(prod) {
                    source.register(&mut out.remote_packages, &mut out.targets);
                    push_unique_clause(remote_clauses, product);
                } else if let Some(remote) = lookup_remote_spm_product(prod) {
                    out.remote_packages.insert(remote.package_clause.to_owned());
                    push_unique_clause(remote_clauses, remote.product_clause);
                } else if !react_native_supplies_pod(prod) {
                    out.pending_pods
                        .insert(PodRequirement::new(&target.name, prod, &[]));
                }
            }
        }
    }
}

fn resolve_target_dependencies(
    target: &SpmTarget,
    layout: Option<&PackageSwiftTargetLayout>,
    local_names: &BTreeSet<&str>,
    spm_pkg_map: &BTreeMap<String, Option<String>>,
    ctx: &BuildContext<'_>,
    expo_product: Option<&str>,
    out: &mut GeneratedTargetSet,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut deps: BTreeSet<String> =
        normalize_base_deps(ctx.core_frameworks, expo_product.is_some())
            .into_iter()
            .collect();
    if expo_product == Some("ExpoModulesCore") {
        deps.remove("ExpoModulesCore");
    }
    let mut local_deps = Vec::new();
    let mut remote_clauses = Vec::new();
    for item in &target.dependencies {
        let mapped = if item == "Hermes" {
            ctx.core_frameworks.hermes_target_name()
        } else if item.contains("_codegen_") {
            "ReactCodegen"
        } else {
            item.rsplit('/').next().unwrap_or(item)
        };
        if let Some(pkg_opt) = spm_pkg_map.get(mapped) {
            if let Some(pkg_identity) = pkg_opt {
                let clause = format!(".product(name: {mapped:?}, package: {pkg_identity:?})");
                push_unique_clause(&mut remote_clauses, &clause);
            }
            continue;
        }
        if mapped == "RNWorklets" && !ctx.installed_rn_packages.contains("react-native-worklets") {
            continue;
        }
        if local_names.contains(mapped) {
            push_unique_dep(&mut local_deps, mapped);
        }
        deps.insert(mapped.to_owned());
    }
    for dep in layout.into_iter().flat_map(|l| l.local_dependencies.iter()) {
        if local_names.contains(dep.as_str()) && dep.as_str() != target.name.as_str() {
            deps.insert(dep.clone());
            push_unique_dep(&mut local_deps, dep);
        }
    }
    append_remote_product_clauses(target, spm_pkg_map, ctx, out, &mut remote_clauses);
    (deps.into_iter().collect(), local_deps, remote_clauses)
}

fn render_dependency_list(string_deps: &[String], raw_clauses: &[String]) -> String {
    let mut items: Vec<String> = string_deps
        .iter()
        .map(|d| serde_json::to_string(d).unwrap_or_else(|_| format!("{d:?}")))
        .collect();
    items.extend(raw_clauses.iter().cloned());
    format!("[{}]", items.join(", "))
}

fn detect_podspec_swift_v6(podspec_path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(podspec_path) else {
        return false;
    };
    text.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.contains("swift_version") && (trimmed.contains("'6") || trimmed.contains("\"6"))
    })
}

fn base_swift_cc_flags(ctx: &BuildContext<'_>, headers_dir: &Path) -> Vec<String> {
    let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
    let mut flags = vec![
        "-Xcc".to_owned(),
        "-ivfsoverlay".to_owned(),
        "-Xcc".to_owned(),
        ctx.header_bridge
            .vfs_yaml_path
            .to_string_lossy()
            .into_owned(),
        "-Xcc".to_owned(),
        format!("-I{}", ctx.header_bridge.react_headers_dir.display()),
        "-Xcc".to_owned(),
        format!("-I{}", headers_dir.display()),
        "-Xcc".to_owned(),
        format!("-I{}", headers_dir.join("SwiftInterop").display()),
        "-Xcc".to_owned(),
        format!("-I{}", derived.display()),
        "-Xcc".to_owned(),
        format!(
            "-fmodule-map-file={}",
            ctx.header_bridge.app_delegate_modulemap_path.display()
        ),
        "-DRCT_NEW_ARCH_ENABLED".to_owned(),
    ];
    flags.extend(release_swift_flags(ctx.configuration));
    if ctx.header_bridge.layout == ReactHeaderLayout::SynthesizedVfs {
        flags.push("-Xcc".to_owned());
        flags.push("-Wno-non-modular-include-in-framework-module".to_owned());
    }
    flags
}

fn dir_contains_c_header(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.file_type().is_ok_and(|ft| ft.is_file()) && has_ext(&entry.path(), "h"))
}

fn collect_codegen_spec_header_dirs(codegen_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(codegen_dir) else {
        return Vec::new();
    };
    let mut dirs = BTreeSet::new();
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) && entry.file_name() != "react" {
            let path = entry.path();
            if dir_contains_c_header(&path) {
                dirs.insert(path);
            }
        }
    }
    dirs.into_iter().collect()
}

fn base_native_c_flags(
    ctx: &BuildContext<'_>,
    headers_dir: &Path,
    codegen_dir: &Path,
) -> Vec<String> {
    let hermes_inc = hermes_headers_dir(&ctx.core_frameworks.hermes);
    let derived = derived_modulemaps_dir(ctx.app_root.path(), ctx.platform_dir_suffix);
    let mut flags = vec![
        "-ivfsoverlay".to_owned(),
        ctx.header_bridge
            .vfs_yaml_path
            .to_string_lossy()
            .into_owned(),
        format!("-I{}", ctx.header_bridge.react_headers_dir.display()),
        format!(
            "-I{}",
            ctx.core_frameworks
                .react_dependencies
                .join("Headers")
                .display()
        ),
    ];
    for sub in ctx.react_header_subdirs {
        flags.push(format!("-I{}", sub.display()));
    }
    flags.extend([
        format!("-I{}", ctx.header_bridge.react_forwarding_dir.display()),
        format!("-I{}", hermes_inc.display()),
        format!("-I{}", headers_dir.display()),
        format!("-I{}", headers_dir.join("SwiftInterop").display()),
        format!("-I{}", codegen_dir.display()),
    ]);
    let codegen_components = codegen_dir.join("react/renderer/components");
    if codegen_components.is_dir() {
        flags.push(format!("-I{}", codegen_components.display()));
    }
    for spec_dir in collect_codegen_spec_header_dirs(codegen_dir) {
        flags.push(format!("-I{}", spec_dir.display()));
    }
    flags.extend([
        format!("-I{}", derived.display()),
        "-DRCT_NEW_ARCH_ENABLED=1".to_owned(),
        format!("-DREACT_NATIVE_MINOR_VERSION={}", ctx.rn_minor),
        "-DFOLLY_NO_CONFIG=1".to_owned(),
        "-DFOLLY_MOBILE=1".to_owned(),
        "-DFOLLY_USE_LIBCPP=1".to_owned(),
        "-DFOLLY_CFG_NO_COROUTINES=1".to_owned(),
    ]);
    if ctx.configuration == BuildConfiguration::Release {
        flags.push(RELEASE_DEFINE.to_owned());
    }
    if ctx.header_bridge.layout == ReactHeaderLayout::SynthesizedVfs {
        flags.push("-Wno-non-modular-include-in-framework-module".to_owned());
    }
    flags
}

fn core_framework_names(fw: &CoreFrameworkPaths) -> Vec<String> {
    let mut names = vec![
        "React".to_owned(),
        "ReactNativeDependencies".to_owned(),
        fw.hermes_target_name().to_owned(),
    ];
    if fw.expo_jsi.is_some() {
        names.push("ExpoModulesJSI".to_owned());
    }
    if fw.expo_core.is_some() {
        names.push("ExpoModulesCore".to_owned());
    }
    names
}

fn normalize_base_deps(fw: &CoreFrameworkPaths, is_expo_module: bool) -> Vec<String> {
    let mut deps = core_framework_names(fw);
    if is_expo_module {
        push_unique_dep(&mut deps, "ExpoModulesCore");
    } else {
        deps.push("ReactCodegen".to_owned());
    }
    deps
}

fn render_linker_settings(frameworks: &[String], libraries: &[String], with_objc: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for fw in ["Foundation", "UIKit"] {
        seen.insert(fw);
        parts.push(format!(".linkedFramework({fw:?})"));
    }
    for fw in frameworks {
        if seen.insert(fw.as_str()) {
            parts.push(format!(".linkedFramework({fw:?})"));
        }
    }
    // Older podspecs still request libstdc++, which modern Apple SDKs no longer ship.
    let mut link_cxx = with_objc;
    for lib in libraries {
        if matches!(lib.as_str(), "stdc++" | "c++") {
            link_cxx = true;
        } else {
            parts.push(format!(".linkedLibrary({lib:?})"));
        }
    }
    if link_cxx {
        parts.push(".linkedLibrary(\"c++\")".to_owned());
    }
    if with_objc {
        parts.push(".unsafeFlags([\"-Xlinker\", \"-ObjC\"])".to_owned());
    }
    format!("[{}]", parts.join(", "))
}

fn derived_modulemaps_dir(app_dir: &Path, platform_dir_suffix: &str) -> PathBuf {
    app_dir
        .join(".build/out/Intermediates.noindex")
        .join(format!("GeneratedModuleMaps-{platform_dir_suffix}"))
}

fn hermes_headers_dir(hermes_xcfw: &Path) -> PathBuf {
    hermes_xcfw
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map_or_else(|| hermes_xcfw.to_path_buf(), |root| root.join("include"))
}

fn root_of_file<'a>(roots: &'a [PathBuf], file: &'a Path) -> &'a Path {
    roots.iter().find(|r| file.starts_with(r)).map_or_else(
        || roots.first().map_or(file, PathBuf::as_path),
        PathBuf::as_path,
    )
}

fn relative_target_name(
    pkg_root: &Path,
    roots: &[PathBuf],
    multi_root: bool,
    file: &Path,
) -> PathBuf {
    if multi_root {
        file.strip_prefix(pkg_root).unwrap_or(file).to_path_buf()
    } else {
        let root = root_of_file(roots, file);
        file.strip_prefix(root).unwrap_or(file).to_path_buf()
    }
}

fn matches_target_pattern(roots: &[PathBuf], file: &Path, pattern: Option<&str>) -> bool {
    let Some(pat) = pattern else {
        return true;
    };
    let root = root_of_file(roots, file);
    let rel = file
        .strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/");
    if matches_glob(&rel, pat) {
        return true;
    }
    if let Some(stripped) = pat.strip_prefix("**/")
        && let Some(base) = file.file_name().and_then(|n| n.to_str())
    {
        return matches_glob(base, stripped);
    }
    false
}

/// Walks up from `start` until a `package.json` is located (bounded to 16 parent hops).
#[must_use]
pub fn locate_package_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    for _ in 0..16 {
        if cur.join("package.json").is_file() {
            return Some(cur);
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent.to_path_buf();
    }
    None
}

fn read_pkg_version(pkg_root: &Path) -> Option<String> {
    let bytes = fs::read(pkg_root.join("package.json")).ok()?;
    let doc: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

pub(crate) fn walk_package_files(root: &Path) -> Result<Vec<PathBuf>, XdevError> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut stack = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(&dir, &err))?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if SKIPPED_WALK_DIRS.contains(&name_str.as_ref()) || name_str.ends_with(".xcodeproj") {
                continue;
            }
            let path = entry.path();
            let ft = entry
                .file_type()
                .map_err(|err| XdevError::io(&path, &err))?;
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                || (ft.is_symlink() && fs::metadata(&path).is_ok_and(|meta| meta.is_file()))
            {
                files.push(path);
                if files.len() >= PACKAGE_FILES_MAX {
                    return Ok(files);
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

fn copy_dir_into_safe_root(
    safe_root: &SafeOutputRoot,
    src_dir: &Path,
    dest_dir: &Path,
) -> Result<(), XdevError> {
    for file in walk_package_files(src_dir)? {
        let rel = file.strip_prefix(src_dir).unwrap_or(&file);
        let bytes = fs::read(&file).map_err(|err| XdevError::io(&file, &err))?;
        safe_root.write_regenerable_if_changed(&dest_dir.join(rel), &bytes)?;
    }
    Ok(())
}

fn is_excluded(root: &Path, path: &Path, excludes: &[String]) -> bool {
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    excludes.iter().any(|pattern| {
        if matches_glob(&rel, pattern) {
            return true;
        }
        let norm = pattern.trim_matches('/').replace('\\', "/");
        !norm.is_empty()
            && (rel == norm
                || rel
                    .strip_prefix(norm.as_str())
                    .is_some_and(|rest| rest.starts_with('/')))
    })
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn is_c_family_source(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        e.eq_ignore_ascii_case("m")
            || e.eq_ignore_ascii_case("mm")
            || e.eq_ignore_ascii_case("c")
            || e.eq_ignore_ascii_case("cpp")
            || e.eq_ignore_ascii_case("cc")
    })
}

fn json_array(items: &[String]) -> String {
    serde_json::to_string(items).unwrap_or_else(|_| "[]".to_owned())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use xdev_core::overlay::prepare_react_header_bridge;

    fn emit_podspec_fallback_targets(
        ctx: &BuildContext<'_>,
        pkg_root: &Path,
        podspec_path: &Path,
        is_expo_module: bool,
        out: &mut GeneratedTargetSet,
    ) -> Result<Vec<String>, XdevError> {
        podspec_context(ctx).with_resolver(|resolver| {
            emit_resolved_podspec_targets(
                resolver,
                ctx,
                pkg_root,
                podspec_path,
                is_expo_module,
                out,
            )
        })
    }

    struct NitroFixture {
        project_dir: PathBuf,
        ios_dir: PathBuf,
        react_xcfw: PathBuf,
        deps_xcfw: PathBuf,
        hermes_xcfw: PathBuf,
        manifest: RnAutolinkingManifest,
    }

    fn setup_fake_frameworks(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let react_xcfw = root.join("React.xcframework");
        let headers = react_xcfw.join("ios-arm64/React.framework/Headers");
        fs::create_dir_all(headers.join("React")).unwrap();
        fs::write(headers.join("React/RCTBridge.h"), "// hdr\n").unwrap();
        let rn_hdrs = root.join("ReactNativeHeaders.xcframework/ios-arm64/Headers");
        fs::create_dir_all(rn_hdrs.join("React")).unwrap();
        fs::write(rn_hdrs.join("module.modulemap"), "module React_React {}\n").unwrap();
        fs::write(rn_hdrs.join("React/RCTBridge.h"), "// hdr\n").unwrap();
        let deps_xcfw = root.join("ReactNativeDependencies.xcframework");
        fs::create_dir_all(&deps_xcfw).unwrap();
        let hermes_xcfw = root.join("hermesvm.xcframework");
        fs::create_dir_all(&hermes_xcfw).unwrap();
        (react_xcfw, deps_xcfw, hermes_xcfw)
    }

    fn setup_nitro_mmkv_fixture(root: &Path) -> NitroFixture {
        let project_dir = root.join("app");
        let ios_dir = project_dir.join("ios");
        fs::create_dir_all(&ios_dir).unwrap();
        fs::write(
            ios_dir.join("Podfile.properties.json"),
            r#"{"expo.sqlite.withSQLCipher":"true"}"#,
        )
        .unwrap();

        let (react_xcfw, deps_xcfw, hermes_xcfw) = setup_fake_frameworks(root);

        let pkg_dir = project_dir.join("node_modules/react-native-mmkv");
        fs::create_dir_all(pkg_dir.join("nitrogen/generated/ios")).unwrap();
        fs::create_dir_all(pkg_dir.join("ios")).unwrap();
        fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"react-native-mmkv","version":"4.0.0"}"#,
        )
        .unwrap();
        fs::write(
            pkg_dir.join("NitroMmkv.podspec"),
            "Pod::Spec.new do |s|\n  s.name = \"NitroMmkv\"\n  s.version = \"4.0.0\"\n  s.source_files = [\n    \"ios/**/*.{swift}\",\n    \"cpp/**/*.{hpp,cpp}\",\n    \"nitrogen/generated/ios/**/*.{swift,cpp,mm}\"\n  ]\n  s.dependency \"React-Core\"\nend\n",
        )
        .unwrap();
        fs::write(
            pkg_dir.join("ios/HybridMmkv.swift"),
            "public final class HybridMmkv {}\n",
        )
        .unwrap();
        fs::write(
            pkg_dir.join("nitrogen/generated/ios/MmkvCpp.cpp"),
            "int x = 1;\n",
        )
        .unwrap();
        fs::write(
            pkg_dir.join("nitrogen/generated/ios/NitroMmkv-Swift-Cxx-Bridge.cpp"),
            "int y = 2;\n",
        )
        .unwrap();

        let manifest = RnAutolinkingManifest {
            dependencies: BTreeMap::from([(
                "react-native-mmkv".to_owned(),
                RnDependencyEntry {
                    name: Some("react-native-mmkv".to_owned()),
                    root: pkg_dir.clone(),
                    platforms: xdev_core::autolinking::RnDependencyPlatforms {
                        ios: Some(xdev_core::autolinking::RnIosPlatformConfig {
                            podspec_path: pkg_dir.join("NitroMmkv.podspec"),
                            version: Some("4.0.0".to_owned()),
                        }),
                    },
                },
            )]),
        };

        NitroFixture {
            project_dir,
            ios_dir,
            react_xcfw,
            deps_xcfw,
            hermes_xcfw,
            manifest,
        }
    }

    #[test]
    fn generates_nitrogen_three_stage_targets_and_autolink_when_from_podspec() {
        let dir = TempDir::new().unwrap();
        let fix = setup_nitro_mmkv_fixture(dir.path());
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let header_bridge = prepare_react_header_bridge(&build_root, &fix.react_xcfw).unwrap();
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("app_pkg")).unwrap();

        let swift_cpp = dir.path().join("swift_inc");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_frameworks = CoreFrameworkPaths {
            react: fix.react_xcfw,
            react_dependencies: fix.deps_xcfw,
            hermes: fix.hermes_xcfw,
            expo_jsi: None,
            expo_core: None,
            expo_worklets: None,
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let installed: BTreeSet<String> = fix.manifest.dependencies.keys().cloned().collect();
        let empty_pods = BTreeSet::new();
        let empty_aliases = BTreeMap::new();
        let ctx = BuildContext {
            project_dir: &fix.project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_frameworks,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "88",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: Some(&fix.ios_dir),
            ruby_bin: None,
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &installed,
            installed_pod_names: &empty_pods,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };

        let generated =
            prepare_rn_library_targets(&ctx, &fix.manifest, None, &BTreeSet::new()).unwrap();
        assert_eq!(generated.pending_packages, Vec::<String>::new());
        assert!(generated.app_dependencies.contains(&"NitroMmkv".to_owned()));
        assert!(
            generated
                .app_dependencies
                .contains(&"NitroMmkvRegistration".to_owned())
        );

        let rendered = generated.targets.join("\n");
        assert!(rendered.contains("name: \"NitroMmkv_Cxx\""));
        assert!(rendered.contains("name: \"NitroMmkv\""));
        assert!(rendered.contains("name: \"NitroMmkvRegistration\""));
        assert!(rendered.contains(".interoperabilityMode(.Cxx)"));

        let pkg_swift = xdev_core::overlay::render_app_package_swift(
            "Lakeside",
            "16.4",
            &[],
            &BTreeMap::new(),
            &generated.targets,
            &generated.app_dependencies,
            &[],
        );
        assert!(pkg_swift.contains("name: \"Lakeside\""));
        assert!(pkg_swift.contains("\"NitroMmkvRegistration\""));
    }

    fn sample_opt_autolink_product(root: &Path) -> (PathBuf, SpmProduct) {
        let pkg_root = root.join("mod");
        fs::create_dir_all(pkg_root.join("ios")).unwrap();
        fs::write(
            pkg_root.join("ios/DemoMod.swift"),
            "public struct Demo {}\n",
        )
        .unwrap();
        let cfg_raw = r#"{
            "name": "DemoMod",
            "spmPackages": [{
                "url": "https://example.com/Opt.git",
                "from": "1.0.0",
                "productName": "OptProduct",
                "autolinkWhen": { "podfileProperty": "enableOpt", "equals": "true" }
            }],
            "targets": [{
                "type": "swift",
                "name": "DemoMod",
                "path": "ios",
                "products": ["OptProduct"]
            }]
        }"#;
        (pkg_root, serde_json::from_str(cfg_raw).unwrap())
    }

    fn emit_opt_product(
        ctx: &BuildContext<'_>,
        pkg_root: &Path,
        product: &SpmProduct,
    ) -> (GeneratedTargetSet, String) {
        let mut out = GeneratedTargetSet::default();
        let emitted =
            emit_spm_product_targets(ctx, pkg_root, "1.0.0", product, false, false, &mut out)
                .unwrap();
        assert!(emitted);
        let src =
            fs::read_to_string(ctx.app_root.path().join("Sources/DemoMod/DemoMod.swift")).unwrap();
        (out, src)
    }

    #[test]
    fn disabled_autolink_when_omits_remote_clause_and_swift_import() {
        let dir = TempDir::new().unwrap();
        let fix = setup_nitro_mmkv_fixture(dir.path());
        let (pkg_root, product) = sample_opt_autolink_product(dir.path());
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("app")).unwrap();
        let header_bridge = prepare_react_header_bridge(&app_root, &fix.react_xcfw).unwrap();
        let swift_cpp = dir.path().join("swift-cpp");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_frameworks = CoreFrameworkPaths {
            react: fix.react_xcfw,
            react_dependencies: fix.deps_xcfw,
            hermes: fix.hermes_xcfw,
            expo_jsi: None,
            expo_core: None,
            expo_worklets: None,
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let empty_set = BTreeSet::new();
        let empty_aliases = BTreeMap::new();
        let ctx = BuildContext {
            project_dir: &fix.project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_frameworks,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "88",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: Some(&fix.ios_dir),
            ruby_bin: None,
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &empty_set,
            installed_pod_names: &empty_set,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };
        let (out, swift_disabled) = emit_opt_product(&ctx, &pkg_root, &product);
        assert!(out.remote_packages.is_empty());
        assert!(out.targets.iter().all(|t| !t.contains("OptProduct")));
        assert!(!swift_disabled.contains("import OptProduct"));

        fs::write(
            fix.ios_dir.join("Podfile.properties.json"),
            r#"{"enableOpt":"true"}"#,
        )
        .unwrap();
        let (out_enabled, swift_enabled) = emit_opt_product(&ctx, &pkg_root, &product);
        assert_eq!(out_enabled.remote_packages.len(), 1);
        assert!(out_enabled.targets.iter().any(|t| t.contains("OptProduct")));
        assert!(swift_enabled.contains("import OptProduct"));
    }

    fn attach_objcxx_nitro_modules(fix: &mut NitroFixture) {
        let pkg = fix
            .project_dir
            .join("node_modules/react-native-nitro-modules");
        fs::create_dir_all(pkg.join("cpp/core")).unwrap();
        fs::create_dir_all(pkg.join("ios/core")).unwrap();
        fs::write(
            pkg.join("package.json"),
            r#"{"name":"react-native-nitro-modules","version":"0.37.1"}"#,
        )
        .unwrap();
        fs::write(
            pkg.join("NitroModules.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'NitroModules'\n  s.version = '0.37.1'\n  s.source_files = ['cpp/**/*.{hpp,cpp}', 'ios/**/*.{hpp,cpp,swift}']\n  s.public_header_files = ['cpp/core/AnyMap.hpp', 'ios/core/ArrayBufferHolder.hpp']\n  s.pod_target_xcconfig = { 'CLANG_CXX_LANGUAGE_STANDARD' => 'c++20', 'SWIFT_OBJC_INTEROP_MODE' => 'objcxx' }\nend\n",
        )
        .unwrap();
        fs::write(pkg.join("cpp/core/AnyMap.hpp"), "namespace margelo {}\n").unwrap();
        fs::write(pkg.join("cpp/core/AnyMap.cpp"), "int nm = 1;\n").unwrap();
        fs::write(
            pkg.join("ios/core/ArrayBufferHolder.hpp"),
            "namespace margelo {}\n",
        )
        .unwrap();
        fs::write(
            pkg.join("ios/core/AnyMap.swift"),
            "public final class AnyMap {}\n",
        )
        .unwrap();
        fs::write(
            fix.project_dir
                .join("node_modules/react-native-mmkv/NitroMmkv.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'NitroMmkv'\n  s.version = '4.0.0'\n  s.source_files = ['ios/**/*.swift', 'nitrogen/generated/ios/**/*.{swift,cpp,mm}']\n  s.compiler_flags = '-x objective-c++'\n  s.dependency 'MMKVCore', '2.4.0'\n  s.pod_target_xcconfig = { 'CLANG_CXX_LANGUAGE_STANDARD' => 'c++20', 'SWIFT_OBJC_INTEROP_MODE' => 'objcxx' }\nend\n",
        )
        .unwrap();
        fix.manifest.dependencies.insert(
            "react-native-nitro-modules".to_owned(),
            RnDependencyEntry {
                name: Some("react-native-nitro-modules".to_owned()),
                root: pkg.clone(),
                platforms: xdev_core::autolinking::RnDependencyPlatforms {
                    ios: Some(xdev_core::autolinking::RnIosPlatformConfig {
                        podspec_path: pkg.join("NitroModules.podspec"),
                        version: Some("0.37.1".to_owned()),
                    }),
                },
            },
        );
    }

    fn assert_mmkv_objcxx_targets(generated: &GeneratedTargetSet, app_root: &Path) {
        assert!(
            generated
                .remote_packages
                .iter()
                .any(|p| p.contains("Tencent/MMKV"))
        );
        let rendered = generated.targets.join("\n");
        assert!(rendered.contains("name: \"NitroModules_Cxx\""));
        assert!(rendered.contains("\"MMKVCore\", package: \"MMKV\""));
        assert!(!rendered.contains("\"-x objective-c++\""));
        let mmkv_targets: Vec<&String> = generated
            .targets
            .iter()
            .filter(|t| {
                t.contains("name: \"NitroMmkv_Cxx\"")
                    || t.contains("name: \"NitroMmkvRegistration\"")
            })
            .collect();
        assert_eq!(mmkv_targets.len(), 2);
        assert!(
            mmkv_targets
                .iter()
                .all(|t| t.contains("\"MMKVCore\", package: \"MMKV\"")
                    && t.contains("\"-x\",\"objective-c++\""))
        );
        let mmap =
            fs::read_to_string(app_root.join("Sources/NitroModules_Cxx/include/module.modulemap"))
                .unwrap();
        assert!(mmap.contains("requires cplusplus"));
        assert!(mmap.contains("header \"AnyMap.hpp\""));
    }

    #[test]
    fn objcxx_interop_podspec_emits_cxx_modulemap_and_mmkvcore_remote_dep() {
        let dir = TempDir::new().unwrap();
        let mut fix = setup_nitro_mmkv_fixture(dir.path());
        attach_objcxx_nitro_modules(&mut fix);
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let header_bridge = prepare_react_header_bridge(&build_root, &fix.react_xcfw).unwrap();
        let app_root = build_root.open_subdir(Path::new("app")).unwrap();
        let swift_cpp = dir.path().join("swift_inc");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_fw = CoreFrameworkPaths {
            react: fix.react_xcfw,
            react_dependencies: fix.deps_xcfw,
            hermes: fix.hermes_xcfw,
            expo_jsi: None,
            expo_core: None,
            expo_worklets: None,
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let installed: BTreeSet<String> = fix.manifest.dependencies.keys().cloned().collect();
        let empty_pods = BTreeSet::new();
        let empty_aliases = BTreeMap::new();
        let ctx = BuildContext {
            project_dir: &fix.project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_fw,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "86",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: Some(&fix.ios_dir),
            ruby_bin: None,
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &installed,
            installed_pod_names: &empty_pods,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };
        let generated =
            prepare_rn_library_targets(&ctx, &fix.manifest, None, &BTreeSet::new()).unwrap();
        assert!(!fix.project_dir.join(".xdev").exists());
        assert!(build_root.path().join("podspecs.lock.json").is_file());
        assert_mmkv_objcxx_targets(&generated, app_root.path());
    }

    #[test]
    fn mmkv_podspec_pinning_below_spm_floor_uses_first_spm_release() {
        let dir = TempDir::new().unwrap();
        let mut fix = setup_nitro_mmkv_fixture(dir.path());
        attach_objcxx_nitro_modules(&mut fix);
        let podspec_path = fix
            .project_dir
            .join("node_modules/react-native-mmkv/NitroMmkv.podspec");
        let podspec = fs::read_to_string(&podspec_path)
            .unwrap()
            .replace("'MMKVCore', '2.4.0'", "'MMKVCore', '2.2.4'");
        fs::write(&podspec_path, podspec).unwrap();

        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let header_bridge = prepare_react_header_bridge(&build_root, &fix.react_xcfw).unwrap();
        let app_root = build_root.open_subdir(Path::new("app")).unwrap();
        let swift_cpp = dir.path().join("swift_inc");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_fw = CoreFrameworkPaths {
            react: fix.react_xcfw,
            react_dependencies: fix.deps_xcfw,
            hermes: fix.hermes_xcfw,
            expo_jsi: None,
            expo_core: None,
            expo_worklets: None,
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let installed: BTreeSet<String> = fix.manifest.dependencies.keys().cloned().collect();
        let empty_pods = BTreeSet::new();
        let empty_aliases = BTreeMap::new();
        let ctx = BuildContext {
            project_dir: &fix.project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_fw,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "81",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: Some(&fix.ios_dir),
            ruby_bin: None,
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &installed,
            installed_pod_names: &empty_pods,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };
        let generated =
            prepare_rn_library_targets(&ctx, &fix.manifest, None, &BTreeSet::new()).unwrap();
        assert!(
            generated
                .remote_packages
                .contains(r#".package(url: "https://github.com/Tencent/MMKV.git", from: "2.4.0")"#),
            "remote_packages={:?}",
            generated.remote_packages
        );
        assert!(
            !generated
                .remote_packages
                .iter()
                .any(|pkg| pkg.contains("2.2.4")),
            "remote_packages={:?}",
            generated.remote_packages
        );
    }

    #[test]
    fn tokenizes_compiler_flags_with_quotes_and_skips_inherited() {
        let raw = vec![
            "-x objective-c++".to_owned(),
            "$(inherited) -DFOO=1 -DBAR=\"a b\"".to_owned(),
            "'-DQUOTED=1'".to_owned(),
        ];
        assert_eq!(
            tokenize_compiler_flags(&raw),
            vec!["-x", "objective-c++", "-DFOO=1", "-DBAR=a b", "-DQUOTED=1",]
        );
    }

    fn setup_some_pod_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let project_dir = root.join("proj");
        let pkg_dir = project_dir.join("node_modules/some-pod");
        fs::create_dir_all(pkg_dir.join("ios/generated/build/generated/ios/ReactCodegen/Spec"))
            .unwrap();
        fs::write(
            pkg_dir.join("SomePod.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'SomePod'\n  s.version = '1.0.0'\n  s.source_files = ['ios/**/*.{h,m,mm}']\n  s.dependency 'React-Core'\nend\n",
        )
        .unwrap();
        fs::write(pkg_dir.join("ios/SomeHeader.h"), "// pub\n").unwrap();
        fs::write(pkg_dir.join("ios/SomeImpl.mm"), "int some_impl = 1;\n").unwrap();
        fs::write(
            pkg_dir.join("ios/generated/build/generated/ios/ReactCodegen/Spec/Spec-generated.mm"),
            "int stale_codegen = 1;\n",
        )
        .unwrap();
        let (react_xcfw, deps_xcfw, hermes_xcfw) = setup_fake_frameworks(root);
        (project_dir, pkg_dir, react_xcfw, deps_xcfw, hermes_xcfw)
    }

    #[test]
    fn podspec_fallback_links_headers_alias_and_skips_stale_codegen() {
        let dir = TempDir::new().unwrap();
        let (project_dir, pkg_dir, react_xcfw, deps_xcfw, hermes_xcfw) =
            setup_some_pod_fixture(dir.path());
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let header_bridge = prepare_react_header_bridge(&build_root, &react_xcfw).unwrap();
        let app_root = build_root.open_subdir(Path::new("app")).unwrap();
        let swift_cpp = dir.path().join("swift_inc");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_fw = CoreFrameworkPaths {
            react: react_xcfw,
            react_dependencies: deps_xcfw,
            hermes: hermes_xcfw,
            expo_jsi: None,
            expo_core: None,
            expo_worklets: None,
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let installed = BTreeSet::from(["some-pod".to_owned()]);
        let pods = BTreeSet::from(["SomePod".to_owned()]);
        let empty_aliases = BTreeMap::new();
        let ctx = BuildContext {
            project_dir: &project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_fw,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "86",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: None,
            ruby_bin: None,
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &installed,
            installed_pod_names: &pods,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };
        let mut out = GeneratedTargetSet::default();
        let deps = emit_podspec_fallback_targets(
            &ctx,
            &pkg_dir,
            &pkg_dir.join("SomePod.podspec"),
            false,
            &mut out,
        )
        .unwrap();
        assert_eq!(deps, vec!["SomePod"]);
        assert!(
            app_root
                .path()
                .join("Headers/SomePod/SomeHeader.h")
                .is_file()
        );
        assert!(
            app_root
                .path()
                .join("Sources/SomePod/native/ios/SomeImpl.mm")
                .is_file()
        );
        assert!(
            !app_root
                .path()
                .join("Sources/SomePod/native/ios/generated/build/generated/ios/ReactCodegen/Spec/Spec-generated.mm")
                .exists()
        );
    }

    fn make_test_spm_dep(
        url: &str,
        kind: &str,
        field: Option<(&str, &str)>,
        products: &[&str],
    ) -> PodspecSpmDependency {
        let requirement = (!kind.is_empty()).then(|| {
            let mut req = PodspecSpmRequirement {
                kind: kind.to_owned(),
                ..Default::default()
            };
            match field {
                Some(("version", v)) => req.version = Some(v.to_owned()),
                Some(("minimumVersion", v)) => req.minimum_version = Some(v.to_owned()),
                Some(("branch", v)) => req.branch = Some(v.to_owned()),
                Some(("revision", v)) => req.revision = Some(v.to_owned()),
                _ => {}
            }
            req
        });
        PodspecSpmDependency {
            url: url.to_owned(),
            requirement,
            products: products.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn assert_spm_case(
        spec_base: &Path,
        url: &str,
        kind: &str,
        field: Option<(&str, &str)>,
        expected_clause: &str,
        expected_slug: &str,
    ) {
        let dep = make_test_spm_dep(url, kind, field, &["Prod"]);
        let (clause, slug) = render_podspec_spm_package_clause(spec_base, &dep).unwrap();
        assert_eq!(clause, expected_clause);
        assert_eq!(slug, expected_slug);
    }

    #[test]
    fn collects_podspec_spm_dependencies_across_requirements() {
        let dir = TempDir::new().unwrap();
        let spec_base = dir.path().join("pkg/ios");
        fs::create_dir_all(&spec_base).unwrap();
        for (url, kind, field, expected, slug) in [
            (
                "https://github.com/clerk/clerk-ios.git",
                "exactVersion",
                Some(("version", "1.8.0")),
                r#".package(url: "https://github.com/clerk/clerk-ios.git", exact: "1.8.0")"#,
                "clerk-ios",
            ),
            (
                "https://github.com/example/major.git",
                "upToNextMajorVersion",
                Some(("minimumVersion", "1.4.0")),
                r#".package(url: "https://github.com/example/major.git", from: "1.4.0")"#,
                "major",
            ),
            (
                "https://github.com/example/minor.git",
                "upToNextMinorVersion",
                Some(("minimumVersion", "1.2.3")),
                r#".package(url: "https://github.com/example/minor.git", "1.2.3"..<"1.3.0")"#,
                "minor",
            ),
            (
                "https://github.com/example/branched.git",
                "branch",
                Some(("branch", "release/v2")),
                r#".package(url: "https://github.com/example/branched.git", branch: "release/v2")"#,
                "branched",
            ),
            (
                "https://github.com/example/pinned.git",
                "revision",
                Some(("revision", "0123456789abcdef")),
                r#".package(url: "https://github.com/example/pinned.git", revision: "0123456789abcdef")"#,
                "pinned",
            ),
        ] {
            assert_spm_case(&spec_base, url, kind, field, expected, slug);
        }
    }

    #[test]
    fn collects_version_range_and_local_podspec_spm_dependencies() {
        let dir = TempDir::new().unwrap();
        let spec_base = dir.path().join("pkg/ios");
        fs::create_dir_all(&spec_base).unwrap();
        let mut range_dep = make_test_spm_dep(
            "https://github.com/example/ranged.git",
            "versionRange",
            Some(("minimumVersion", "2.0.0")),
            &["Ranged"],
        );
        if let Some(req) = range_dep.requirement.as_mut() {
            req.maximum_version = Some("3.0.0".to_owned());
        }
        let (r_clause, r_slug) = render_podspec_spm_package_clause(&spec_base, &range_dep).unwrap();
        assert_eq!(
            r_clause,
            r#".package(url: "https://github.com/example/ranged.git", "2.0.0"..<"3.0.0")"#
        );
        assert_eq!(r_slug, "ranged");
        let local_clause = format!(
            ".package(path: {:?})",
            spec_base.join("../vendor/LocalKit").to_string_lossy()
        );
        assert_spm_case(
            &spec_base,
            "../vendor/LocalKit",
            "",
            None,
            &local_clause,
            "LocalKit",
        );
    }

    #[test]
    fn rejects_unsafe_podspec_spm_dependencies() {
        let dir = TempDir::new().unwrap();
        let spec_base = dir.path().join("pkg/ios");
        fs::create_dir_all(&spec_base).unwrap();
        for bad_dep in [
            make_test_spm_dep("https://user:token@github.com/a/b.git", "", None, &["B"]),
            make_test_spm_dep("https://github.com/a/b.git?foo=1", "", None, &["B"]),
            make_test_spm_dep("https://github.com/a/b.git#frag", "", None, &["B"]),
            make_test_spm_dep("https://github.com/a/b.git\n", "", None, &["B"]),
            make_test_spm_dep("https://github.com/a/b.git", "unknownKind", None, &["B"]),
        ] {
            let err = render_podspec_spm_package_clause(&spec_base, &bad_dep).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidManifest);
        }
    }

    fn setup_clerk_style_pod_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let project_dir = root.join("proj");
        let pkg_root = project_dir.join("node_modules/@clerk/expo-native-components");
        let ios_dir = pkg_root.join("ios");
        fs::create_dir_all(&ios_dir).unwrap();
        fs::write(pkg_root.join("package.json"), r#"{"version":"1.0.0"}"#).unwrap();
        fs::write(
            ios_dir.join("ClerkExpo.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'ClerkExpo'\n  s.version = '1.0.0'\n  s.swift_version = '5.10'\n  s.dependency 'ExpoModulesCore'\n  spm_dependency(s, url: 'https://github.com/clerk/clerk-ios.git', requirement: { :kind => 'exactVersion', :version => '1.8.0' }, products: ['ClerkKit', 'ClerkKitUI'])\n  s.source_files = 'ClerkBridge.swift'\nend\n",
        )
        .unwrap();
        fs::write(
            ios_dir.join("ClerkBridge.swift"),
            "import ClerkKit\nimport ClerkKitUI\npublic struct ClerkBridge {}\n",
        )
        .unwrap();
        (project_dir, pkg_root, ios_dir)
    }

    #[test]
    fn emit_podspec_fallback_propagates_clerk_style_swift_spm_dependency() {
        let dir = TempDir::new().unwrap();
        let (project_dir, pkg_root, ios_dir) = setup_clerk_style_pod_fixture(dir.path());
        let (react_xcfw, deps_xcfw, hermes_xcfw) = setup_fake_frameworks(dir.path());
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let header_bridge = prepare_react_header_bridge(&build_root, &react_xcfw).unwrap();
        let app_root = build_root.open_subdir(Path::new("app")).unwrap();
        let swift_cpp = dir.path().join("swift_inc");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_fw = CoreFrameworkPaths {
            react: react_xcfw,
            react_dependencies: deps_xcfw,
            hermes: hermes_xcfw,
            expo_jsi: None,
            expo_core: Some(dir.path().join("ExpoModulesCore.xcframework")),
            expo_worklets: None,
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let installed = BTreeSet::from(["@clerk/expo-native-components".to_owned()]);
        let pods = BTreeSet::from(["ClerkExpo".to_owned()]);
        let empty_aliases = BTreeMap::new();
        let ctx = BuildContext {
            project_dir: &project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_fw,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "88",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: None,
            ruby_bin: Some(Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../xdev-core/tests/fixtures/isolated-ruby"
            ))),
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &installed,
            installed_pod_names: &pods,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };
        let mut out = GeneratedTargetSet::default();
        let deps = emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &ios_dir.join("ClerkExpo.podspec"),
            true,
            &mut out,
        )
        .unwrap();
        assert_eq!(deps, vec!["ClerkExpo"]);
        assert!(out.remote_packages.contains(
            r#".package(url: "https://github.com/clerk/clerk-ios.git", exact: "1.8.0")"#
        ));
        let target = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"ClerkExpo\""))
            .unwrap();
        assert!(target.contains(r#".product(name: "ClerkKit", package: "clerk-ios")"#));
        assert!(target.contains(r#".product(name: "ClerkKitUI", package: "clerk-ios")"#));
    }

    fn setup_expo_modules_core_fixture(root: &Path) -> (PathBuf, PathBuf, ExpoAutolinkingManifest) {
        let project_dir = root.join("proj");
        let pkg_root = project_dir.join("node_modules/expo-modules-core");
        fs::create_dir_all(pkg_root.join("ios/Worklets")).unwrap();
        fs::create_dir_all(pkg_root.join("ios/WorkletsAdapter")).unwrap();
        fs::write(
            pkg_root.join("package.json"),
            r#"{"name":"expo-modules-core","version":"58.1.0"}"#,
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/Worklets/Worklets.swift"),
            "public struct WorkletsMarker {}\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/WorkletsAdapter/ExpoWorkletsBridgeProvider.mm"),
            "int adapter_stub = 1;\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("spm.config.json"),
            r#"{
              "products": [
                { "name": "ExpoModulesCore", "targets": [] },
                {
                  "name": "ExpoModulesWorklets",
                  "targets": [
                    { "type": "swift", "name": "ExpoModulesWorklets", "path": "ios/Worklets", "dependencies": ["ExpoModulesCore"] }
                  ]
                },
                {
                  "name": "ExpoModulesWorkletsAdapter",
                  "sourceOnly": true,
                  "autolinkWhen": { "podName": "RNWorklets" },
                  "targets": [
                    { "type": "objc", "name": "ExpoModulesWorkletsAdapter", "path": "ios/WorkletsAdapter", "dependencies": ["ExpoModulesCore", "ExpoModulesWorklets", "RNWorklets"] }
                  ]
                }
              ]
            }"#,
        )
        .unwrap();
        let manifest = ExpoAutolinkingManifest {
            modules: vec![ExpoModuleEntry {
                package_name: "expo-modules-core".to_owned(),
                package_version: "58.1.0".to_owned(),
                pods: vec![xdev_core::autolinking::ExpoPodEntry {
                    pod_name: "ExpoModulesCore".to_owned(),
                    podspec_dir: pkg_root.clone(),
                }],
                swift_module_names: Vec::new(),
                debug_only: false,
                modules: Vec::new(),
                app_delegate_subscribers: Vec::new(),
                react_delegate_handlers: Vec::new(),
            }],
        };
        (project_dir, pkg_root, manifest)
    }

    #[test]
    fn emits_expo_modules_worklets_adapter_only_when_rn_worklets_pod_installed() {
        let dir = TempDir::new().unwrap();
        let (project_dir, _, manifest) = setup_expo_modules_core_fixture(dir.path());
        let (react_xcfw, deps_xcfw, hermes_xcfw) = setup_fake_frameworks(dir.path());
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let header_bridge = prepare_react_header_bridge(&build_root, &react_xcfw).unwrap();
        let app_root = build_root.open_subdir(Path::new("app")).unwrap();
        let swift_cpp = dir.path().join("swift_inc");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_fw = CoreFrameworkPaths {
            react: react_xcfw,
            react_dependencies: deps_xcfw,
            hermes: hermes_xcfw,
            expo_jsi: Some(dir.path().join("ExpoModulesJSI.xcframework")),
            expo_core: Some(dir.path().join("ExpoModulesCore.xcframework")),
            expo_worklets: Some(dir.path().join("ExpoModulesWorklets.xcframework")),
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let empty = BTreeSet::new();
        let pkgs = BTreeSet::from(["react-native-worklets".to_owned()]);
        let pods = BTreeSet::from(["RNWorklets".to_owned()]);
        let empty_aliases = BTreeMap::new();
        let ctx_with = BuildContext {
            project_dir: &project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_fw,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "88",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: None,
            ruby_bin: None,
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &pkgs,
            installed_pod_names: &pods,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };
        let out_with = prepare_expo_module_targets(&ctx_with, &manifest).unwrap();
        assert_eq!(
            out_with.app_dependencies,
            vec!["ExpoModulesWorkletsAdapter"]
        );
        let rendered = out_with.targets.join("\n");
        assert!(!rendered.contains("name: \"ExpoModulesWorklets\""));
        let adapter = out_with
            .targets
            .iter()
            .find(|t| t.contains("name: \"ExpoModulesWorkletsAdapter\""))
            .unwrap();
        assert!(adapter.contains("-ObjC"));
        assert!(adapter.contains("RNWorklets"));
        assert!(adapter.contains("ExpoModulesWorklets"));

        let ctx_without = BuildContext {
            installed_pod_names: &empty,
            ..ctx_with
        };
        let out_without = prepare_expo_module_targets(&ctx_without, &manifest).unwrap();
        assert_eq!(out_without.app_dependencies, Vec::<String>::new());
        assert_eq!(out_without.targets, Vec::<String>::new());
    }

    fn setup_hyphenated_rn_menu_fixture(root: &Path) -> (PathBuf, PathBuf) {
        let project_dir = root.join("proj");
        let pkg_root = project_dir.join("node_modules/@react-native-menu/menu");
        fs::create_dir_all(pkg_root.join("ios")).unwrap();
        fs::write(
            pkg_root.join("react-native-menu.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'react-native-menu'\n  s.version = '2.0.0'\n  s.source_files = 'ios/*.{h,m,mm,swift}'\nend\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/MenuBridge.h"),
            "#import <Foundation/Foundation.h>\n@interface MenuHelper : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/MenuView.mm"),
            "#import \"react_native_menu-Swift.h\"\nint menu_view = 1;\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/MenuImpl.swift"),
            "public class MenuImpl {}\n",
        )
        .unwrap();
        (project_dir, pkg_root)
    }

    #[test]
    fn sanitizes_hyphenated_bridge_modulemap_for_mixed_rn_pod() {
        let dir = TempDir::new().unwrap();
        let (project_dir, pkg_root) = setup_hyphenated_rn_menu_fixture(dir.path());
        let (react_xcfw, deps_xcfw, hermes_xcfw) = setup_fake_frameworks(dir.path());
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let header_bridge = prepare_react_header_bridge(&build_root, &react_xcfw).unwrap();
        let app_root = build_root.open_subdir(Path::new("app")).unwrap();
        let swift_cpp = dir.path().join("swift_inc");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_fw = CoreFrameworkPaths {
            react: react_xcfw,
            react_dependencies: deps_xcfw,
            hermes: hermes_xcfw,
            expo_jsi: None,
            expo_core: None,
            expo_worklets: None,
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let installed = BTreeSet::new();
        let empty_aliases = BTreeMap::new();
        let ctx = BuildContext {
            project_dir: &project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_fw,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "88",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: None,
            ruby_bin: None,
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &installed,
            installed_pod_names: &installed,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("react-native-menu.podspec"),
            false,
            &mut out,
        )
        .unwrap();
        let modmap = fs::read_to_string(
            app_root
                .path()
                .join("Bridges/react_native_menuSwift_Bridge.modulemap"),
        )
        .unwrap();
        assert!(modmap.contains("module react_native_menuSwift_Bridge {"));
        let swift_src = fs::read_to_string(
            app_root
                .path()
                .join("Sources/react-native-menuSwift/ios/MenuImpl.swift"),
        )
        .unwrap();
        assert!(swift_src.contains("import react_native_menuSwift_Bridge"));
    }

    fn setup_expo_app_metrics_fixture(root: &Path) -> (PathBuf, PathBuf) {
        let project_dir = root.join("proj");
        let pkg_root = project_dir.join("node_modules/expo-app-metrics");
        let ios_dir = pkg_root.join("ios");
        fs::create_dir_all(ios_dir.join("AppStartup")).unwrap();
        fs::write(
            ios_dir.join("ExpoAppMetrics.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'ExpoAppMetrics'\n  s.version = '58.0.15'\n  s.dependency 'ExpoModulesCore'\n  s.dependency 'EASClient'\n  s.dependency 'EXUpdatesInterface'\n  s.source_files = '**/*.{h,m,mm,swift}'\nend\n",
        )
        .unwrap();
        fs::write(
            ios_dir.join("EXReactMarker.h"),
            "#ifdef __cplusplus\n#import <cxxreact/ReactMarker.h>\nusing namespace facebook::react::ReactMarker;\n#endif\n@interface EXAppMetricsReactMarker : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(
            ios_dir.join("EXReactMarker.mm"),
            "#import <ExpoAppMetrics/EXReactMarker.h>\nint marker = 1;\n",
        )
        .unwrap();
        fs::write(
            ios_dir.join("AppStartup/AppLoadTimeProvider.h"),
            "#import <Foundation/Foundation.h>\n@interface EXAppLoadTimeProvider : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(
            ios_dir.join("AppStartup/AppLoadTimeProvider.m"),
            "#import <ExpoAppMetrics/AppLoadTimeProvider.h>\nint provider = 1;\n",
        )
        .unwrap();
        fs::write(
            ios_dir.join("Metrics.swift"),
            "import EXUpdatesInterface\npublic struct Metrics {}\n",
        )
        .unwrap();
        (project_dir, pkg_root)
    }

    fn assert_expo_app_metrics_reoriented(app_root: &Path, out: &GeneratedTargetSet) {
        let objc_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"ExpoAppMetrics_ObjC\""))
            .unwrap();
        assert!(!objc_t.contains("ExpoAppMetricsSwift"));
        let swift_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"ExpoAppMetrics\""))
            .unwrap();
        assert!(swift_t.contains("\"ExpoAppMetrics_ObjC\""));
        assert!(swift_t.contains("\"EASClient\""));
        assert!(swift_t.contains("\"EXUpdatesInterface\""));
        let umbrella = fs::read_to_string(
            app_root.join("Sources/ExpoAppMetrics_ObjC/include/ExpoAppMetrics_ObjC_Umbrella.h"),
        )
        .unwrap();
        assert!(umbrella.contains("#import <Foundation/Foundation.h>"));
        assert!(umbrella.contains("#import <UIKit/UIKit.h>"));
        assert!(umbrella.contains("#import \"AppStartup/AppLoadTimeProvider.h\""));
        assert!(umbrella.contains("#import \"EXReactMarker.h\""));
        let swift_src =
            fs::read_to_string(app_root.join("Sources/ExpoAppMetrics/Metrics.swift")).unwrap();
        assert!(swift_src.contains("import ExpoAppMetrics_ObjC"));
        assert!(!app_root.join("Bridges").exists());
    }

    #[test]
    fn reorients_expo_mixed_pod_generates_umbrella_and_propagates_pod_deps() {
        let dir = TempDir::new().unwrap();
        let (project_dir, pkg_root) = setup_expo_app_metrics_fixture(dir.path());
        let (react_xcfw, deps_xcfw, hermes_xcfw) = setup_fake_frameworks(dir.path());
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let header_bridge = prepare_react_header_bridge(&build_root, &react_xcfw).unwrap();
        let app_root = build_root.open_subdir(Path::new("app")).unwrap();
        let swift_cpp = dir.path().join("swift_inc");
        fs::create_dir_all(&swift_cpp).unwrap();
        let core_fw = CoreFrameworkPaths {
            react: react_xcfw,
            react_dependencies: deps_xcfw,
            hermes: hermes_xcfw,
            expo_jsi: Some(dir.path().join("ExpoModulesJSI.xcframework")),
            expo_core: Some(dir.path().join("ExpoModulesCore.xcframework")),
            expo_worklets: None,
        };
        let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
        let installed = BTreeSet::new();
        let pods = BTreeSet::from(["EASClient".to_owned(), "EXUpdatesInterface".to_owned()]);
        let empty_aliases = BTreeMap::new();
        let ctx = BuildContext {
            project_dir: &project_dir,
            app_root: &app_root,
            frameworks_root: dir.path(),
            codegen_ios_dir: &dir.path().join("codegen"),
            header_bridge: &header_bridge,
            react_header_subdirs: &react_subdirs,
            core_frameworks: &core_fw,
            swift_cpp_include: &swift_cpp,
            macro_plugin_flags: &[],
            rn_minor: "88",
            configuration: BuildConfiguration::Debug,
            project_ios_dir: None,
            ruby_bin: None,
            platform_dir_suffix: "iphoneos",
            installed_rn_packages: &installed,
            installed_pod_names: &pods,
            pod_target_aliases: &empty_aliases,
            darwin_sdk_version: None,
        };
        let mut out = GeneratedTargetSet::default();
        let deps = emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("ios/ExpoAppMetrics.podspec"),
            true,
            &mut out,
        )
        .unwrap();
        assert_eq!(deps, vec!["ExpoAppMetrics"]);
        assert_expo_app_metrics_reoriented(app_root.path(), &out);
    }

    struct PodFallbackHarness {
        dir: TempDir,
        project_dir: PathBuf,
        _build_root: SafeOutputRoot,
        codegen_ios_dir: PathBuf,
        app_root: SafeOutputRoot,
        header_bridge: ReactHeaderBridge,
        react_subdirs: Vec<PathBuf>,
        core_fw: CoreFrameworkPaths,
        swift_cpp: PathBuf,
        installed: BTreeSet<String>,
        pods: BTreeSet<String>,
        pod_aliases: BTreeMap<String, Vec<String>>,
    }

    impl PodFallbackHarness {
        fn new(installed: &[&str], pods: &[&str]) -> Self {
            let dir = TempDir::new().unwrap();
            let project_dir = dir.path().join("proj");
            fs::create_dir_all(&project_dir).unwrap();
            let (react_xcfw, deps_xcfw, hermes_xcfw) = setup_fake_frameworks(dir.path());
            let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
            let codegen_ios_dir = build_root.path().join("codegen");
            let header_bridge = prepare_react_header_bridge(&build_root, &react_xcfw).unwrap();
            let app_root = build_root.open_subdir(Path::new("app")).unwrap();
            let swift_cpp = dir.path().join("swift_inc");
            fs::create_dir_all(&swift_cpp).unwrap();
            let core_fw = CoreFrameworkPaths {
                react: react_xcfw,
                react_dependencies: deps_xcfw,
                hermes: hermes_xcfw,
                expo_jsi: Some(dir.path().join("ExpoModulesJSI.xcframework")),
                expo_core: Some(dir.path().join("ExpoModulesCore.xcframework")),
                expo_worklets: None,
            };
            let react_subdirs = collect_header_dirs(&header_bridge.react_headers_dir).unwrap();
            Self {
                dir,
                project_dir,
                _build_root: build_root,
                codegen_ios_dir,
                app_root,
                header_bridge,
                react_subdirs,
                core_fw,
                swift_cpp,
                installed: installed.iter().map(|s| (*s).to_owned()).collect(),
                pods: pods.iter().map(|s| (*s).to_owned()).collect(),
                pod_aliases: BTreeMap::new(),
            }
        }

        fn ctx(&self) -> BuildContext<'_> {
            BuildContext {
                project_dir: &self.project_dir,
                app_root: &self.app_root,
                frameworks_root: self.dir.path(),
                codegen_ios_dir: &self.codegen_ios_dir,
                header_bridge: &self.header_bridge,
                react_header_subdirs: &self.react_subdirs,
                core_frameworks: &self.core_fw,
                swift_cpp_include: &self.swift_cpp,
                macro_plugin_flags: &[],
                rn_minor: "88",
                configuration: BuildConfiguration::Debug,
                project_ios_dir: None,
                ruby_bin: None,
                platform_dir_suffix: "iphoneos",
                installed_rn_packages: &self.installed,
                installed_pod_names: &self.pods,
                pod_target_aliases: &self.pod_aliases,
                darwin_sdk_version: None,
            }
        }
    }

    fn collect_staged_files(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                collect_staged_files(&entry.path(), out);
            } else if file_type.is_file() {
                out.insert(entry.path(), fs::read(entry.path()).unwrap());
            }
        }
    }

    #[test]
    fn app_targets_are_staged_without_syncs_and_repaired_after_a_crash() {
        let h = PodFallbackHarness::new(&["mixed-demo"], &["MixedDemo"]);
        let pkg_root = h.project_dir.join("node_modules/mixed-demo");
        fs::create_dir_all(pkg_root.join("ios")).unwrap();
        fs::create_dir_all(h.codegen_ios_dir.join("ReactCodegen")).unwrap();
        for (path, text) in [
            (
                pkg_root.join("MixedDemo.podspec"),
                "Pod::Spec.new do |s|\nend\n",
            ),
            (
                pkg_root.join("MixedDemo.podspec.json"),
                r#"{"name":"MixedDemo","version":"1.0.0","source_files":"ios/**/*.{h,mm,swift}"}"#,
            ),
            (
                pkg_root.join("ios/Demo.h"),
                "#import <Foundation/Foundation.h>\n@interface Demo : NSObject\n@end\n",
            ),
            (pkg_root.join("ios/Demo.mm"), "int demo = 1;\n"),
            (pkg_root.join("ios/Demo.swift"), "public class Demo {}\n"),
            (
                h.codegen_ios_dir.join("ReactCodegen/Spec.h"),
                "#pragma once\n",
            ),
        ] {
            fs::write(path, text).unwrap();
        }
        let stage = || {
            prepare_codegen_targets(&h.ctx()).unwrap();
            emit_podspec_fallback_targets(
                &h.ctx(),
                &pkg_root,
                &pkg_root.join("MixedDemo.podspec"),
                false,
                &mut GeneratedTargetSet::default(),
            )
            .unwrap();
            let mut files = BTreeMap::new();
            collect_staged_files(h.app_root.path(), &mut files);
            files
        };
        let before = xdev_core::overlay::staged_files_synced();
        let cold = stage();
        let names: Vec<_> = cold.keys().filter_map(|path| path.file_name()).collect();
        for expected in ["Spec.h", "Demo.mm", "Demo.swift", "module.modulemap"] {
            assert!(
                names.contains(&std::ffi::OsStr::new(expected)),
                "{expected}"
            );
        }
        for path in cold.keys() {
            fs::write(path, "").unwrap();
        }
        assert_eq!(stage(), cold);
        assert_eq!(xdev_core::overlay::staged_files_synced(), before);
    }

    #[test]
    fn private_headers_skip_swift_bridge_and_wire_vendored_framework() {
        let h = PodFallbackHarness::new(&["enrm-demo"], &["EnrmDemo"]);
        let pkg_root = h.project_dir.join("node_modules/enrm-demo");
        fs::create_dir_all(pkg_root.join("cpp/vendor")).unwrap();
        fs::create_dir_all(pkg_root.join("ios/utils")).unwrap();
        fs::create_dir_all(pkg_root.join("ios/vendor/RaTeX.xcframework")).unwrap();
        fs::write(pkg_root.join("ios/vendor/RaTeX.xcframework/Info.plist"), "").unwrap();
        fs::write(
            pkg_root.join("EnrmDemo.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'EnrmDemo'\nend\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("EnrmDemo.podspec.json"),
            r#"{"name":"EnrmDemo","version":"1.0.0","private_header_files":"ios/**/*.h","vendored_frameworks":"ios/vendor/RaTeX.xcframework","pod_target_xcconfig":{"HEADER_SEARCH_PATHS":"\"$(PODS_TARGET_SRCROOT)/cpp/vendor\""},"source_files":"ios/**/*.{h,mm,swift}"}"#,
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/utils/PrivateHelper.h"),
            "#import <Foundation/Foundation.h>\n@interface PrivateHelper : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(pkg_root.join("ios/Impl.mm"), "int enrm_impl = 1;\n").unwrap();
        fs::write(
            pkg_root.join("ios/Bridge.swift"),
            "public class EnrmBridge {}\n",
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        let deps = emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("EnrmDemo.podspec"),
            false,
            &mut out,
        )
        .unwrap();
        assert_eq!(deps, vec!["RaTeX", "EnrmDemo"]);
        assert!(!h.app_root.path().join("Bridges").exists());

        let swift_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"EnrmDemoSwift\""))
            .unwrap();
        let objc_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"EnrmDemo\""))
            .unwrap();
        assert!(swift_t.contains("\"RaTeX\""));
        assert!(objc_t.contains("\"RaTeX\""));
        let expected_inc = format!("-I{}", pkg_root.join("cpp/vendor").display());
        let (c_part, cxx_part) = objc_t.split_once("cxxSettings:").unwrap();
        assert!(c_part.contains(&expected_inc));
        assert!(cxx_part.contains(&expected_inc));
    }

    fn setup_bridge_demo(project_dir: &Path) -> PathBuf {
        let pkg_root = project_dir.join("node_modules/bridge-demo");
        for sub in ["ios/a", "ios/b", "ios/c"] {
            fs::create_dir_all(pkg_root.join(sub)).unwrap();
        }
        fs::write(
            pkg_root.join("BridgeDemo.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'BridgeDemo'\n  s.version = '1.0.0'\n  s.source_files = 'ios/**/*.{h,mm,swift}'\nend\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/a/PubA.h"),
            "#import <Foundation/Foundation.h>\n@interface PubA : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/b/PubB.h"),
            "#import \"PubA.h\"\n@interface PubB : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/c/CycleHeader.h"),
            "#import \"BridgeDemo-Swift.h\"\n@interface CycleHelper : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(pkg_root.join("ios/Demo.mm"), "int demo = 1;\n").unwrap();
        fs::write(
            pkg_root.join("ios/Demo.swift"),
            "public final class Demo {}\n",
        )
        .unwrap();
        pkg_root
    }

    #[test]
    fn swift_bridge_adds_header_search_paths_and_skips_swift_header_cycle() {
        let h = PodFallbackHarness::new(&["bridge-demo"], &["BridgeDemo"]);
        let pkg_root = setup_bridge_demo(&h.project_dir);
        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("BridgeDemo.podspec"),
            false,
            &mut out,
        )
        .unwrap();

        let modmap = fs::read_to_string(
            h.app_root
                .path()
                .join("Bridges/BridgeDemoSwift_Bridge.modulemap"),
        )
        .unwrap();
        assert!(modmap.contains("PubA.h"));
        assert!(modmap.contains("PubB.h"));
        assert!(!modmap.contains("CycleHeader.h"));

        let swift_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"BridgeDemoSwift\""))
            .unwrap();
        assert!(swift_t.contains(&format!(
            "\"-Xcc\",\"-I{}\"",
            pkg_root.join("ios/a").display()
        )));
        assert!(swift_t.contains(&format!(
            "\"-Xcc\",\"-I{}\"",
            pkg_root.join("ios/b").display()
        )));
    }

    fn setup_t3_highlights_demo(project_dir: &Path) -> PathBuf {
        let pkg_root = project_dir.join("node_modules/t3-highlights");
        fs::create_dir_all(pkg_root.join("Vendor")).unwrap();
        fs::create_dir_all(pkg_root.join("nitrogen/generated/ios")).unwrap();
        fs::write(
            pkg_root.join("T3HighlightsNative.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'T3HighlightsNative'\nend\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("T3HighlightsNative.podspec.json"),
            r#"{"name":"T3HighlightsNative","version":"1.0.0","dependencies":{"NitroModules":[]},"pod_target_xcconfig":{"SWIFT_OBJC_INTEROP_MODE":"objcxx","GCC_C_LANGUAGE_STANDARD":"gnu99","HEADER_SEARCH_PATHS":"$(inherited) \"${PODS_TARGET_SRCROOT}/Vendor\""},"source_files":["Vendor/*.{c,h}","nitrogen/generated/ios/**/*.{swift,mm,hpp}"]}"#,
        )
        .unwrap();
        fs::write(pkg_root.join("Vendor/highlights.h"), "int hi(void);\n").unwrap();
        fs::write(
            pkg_root.join("Vendor/highlights.c"),
            "int hi(void) { return 1; }\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("nitrogen/generated/ios/T3HighlightsNative-Swift-Cxx-Umbrella.hpp"),
            "#pragma once\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("nitrogen/generated/ios/HybridHighlighter.swift"),
            "public final class HybridHighlighter {}\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("nitrogen/generated/ios/T3HighlightsNativeAutolinking.mm"),
            "int reg = 1;\n",
        )
        .unwrap();
        pkg_root
    }

    #[test]
    fn nitro_three_stage_dedups_nitro_modules_and_applies_c_standard() {
        let h = PodFallbackHarness::new(
            &["react-native-nitro-modules", "t3-highlights"],
            &["NitroModules", "T3HighlightsNative"],
        );
        let pkg_root = setup_t3_highlights_demo(&h.project_dir);
        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        let deps = emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("T3HighlightsNative.podspec"),
            false,
            &mut out,
        )
        .unwrap();
        assert_eq!(
            deps,
            vec!["T3HighlightsNative", "T3HighlightsNativeRegistration"]
        );

        let swift_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"T3HighlightsNative\""))
            .unwrap();
        let (swift_deps, _) = swift_t.split_once(", swiftSettings:").unwrap();
        assert_eq!(swift_deps.matches("\"NitroModules\"").count(), 1);

        let reg_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"T3HighlightsNativeRegistration\""))
            .unwrap();
        let (reg_deps, _) = reg_t.split_once(", sources:").unwrap();
        assert_eq!(reg_deps.matches("\"NitroModules\"").count(), 1);

        let cxx_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"T3HighlightsNative_Cxx\""))
            .unwrap();
        let (c_part, cxx_part) = cxx_t.split_once("cxxSettings:").unwrap();
        let vendor_inc = format!("-I{}", pkg_root.join("Vendor").display());
        assert!(c_part.contains("\"-std=gnu99\""));
        assert!(c_part.contains(&vendor_inc));
        assert!(!cxx_part.contains("\"-std=gnu99\""));
        assert!(cxx_part.contains("\"-std=c++20\""));
    }

    #[test]
    fn podspec_resource_bundles_stage_swift_spm_resources_and_skip_objc_target() {
        let h = PodFallbackHarness::new(&["ratex-pod"], &["RatexPod"]);
        let pkg_root = h.project_dir.join("node_modules/ratex-pod");
        fs::create_dir_all(pkg_root.join("ios/vendor/Fonts")).unwrap();
        fs::write(
            pkg_root.join("ios/vendor/Fonts/KaTeX_Main-Regular.ttf"),
            b"fake-ttf",
        )
        .unwrap();
        fs::write(
            pkg_root.join("RatexPod.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'RatexPod'\n  s.version = '1.0.0'\n  s.resource_bundles = { 'RaTeXCoreFonts' => ['ios/vendor/Fonts/*.ttf'] }\n  s.source_files = 'ios/**/*.{m,swift}'\nend\n",
        )
        .unwrap();
        fs::write(pkg_root.join("ios/Impl.m"), "int r = 1;\n").unwrap();
        fs::write(
            pkg_root.join("ios/Loader.swift"),
            "public struct Loader {}\n",
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("RatexPod.podspec"),
            false,
            &mut out,
        )
        .unwrap();

        assert_eq!(out.pod_resource_bundles.len(), 1);
        assert_eq!(out.pod_resource_bundles[0].bundle_name, "RaTeXCoreFonts");
        assert_eq!(
            out.pod_resource_bundles[0].files,
            vec![pkg_root.join("ios/vendor/Fonts/KaTeX_Main-Regular.ttf")]
        );
        assert!(
            h.app_root
                .path()
                .join("Sources/RatexPodSwift/_XdevResources/KaTeX_Main-Regular.ttf")
                .is_file()
        );

        let swift_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"RatexPodSwift\""))
            .unwrap();
        let copy_idx = swift_t
            .find("resources: [.copy(\"_XdevResources/KaTeX_Main-Regular.ttf\")], ")
            .unwrap();
        let settings_idx = swift_t.find("swiftSettings:").unwrap();
        assert!(copy_idx < settings_idx);

        let objc_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"RatexPod\""))
            .unwrap();
        assert!(!objc_t.contains("resources:"));
    }

    #[test]
    fn stage_pod_resource_bundles_creates_info_plist_preserves_existing_and_skips_unsafe() {
        let dir = TempDir::new().unwrap();
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("app")).unwrap();
        let res_root = app_root.open_subdir(Path::new("Resources")).unwrap();
        let existing_dir = res_root.path().join("EXConstants.bundle");
        fs::create_dir_all(&existing_dir).unwrap();
        fs::write(existing_dir.join("marker.txt"), b"keep").unwrap();

        let src_dir = dir.path().join("icons");
        fs::create_dir_all(&src_dir).unwrap();
        let icon = src_dir.join("issue@2x.png");
        fs::write(&icon, b"pngdata").unwrap();

        let bundles = vec![
            PodResourceBundle {
                bundle_name: "EXConstants".to_owned(),
                files: vec![icon.clone()],
            },
            PodResourceBundle {
                bundle_name: "../escape".to_owned(),
                files: vec![icon.clone()],
            },
            PodResourceBundle {
                bundle_name: "T3NativeControlIcons".to_owned(),
                files: vec![icon],
            },
        ];
        let entries = stage_pod_resource_bundles(&app_root, res_root.path(), &bundles).unwrap();
        assert_eq!(entries, vec!["Resources/T3NativeControlIcons.bundle"]);
        assert_eq!(fs::read(existing_dir.join("marker.txt")).unwrap(), b"keep");
        assert!(!existing_dir.join("issue@2x.png").exists());
        assert!(!dir.path().join("escape.bundle").exists());

        let staged_dir = res_root.path().join("T3NativeControlIcons.bundle");
        assert_eq!(
            fs::read(staged_dir.join("issue@2x.png")).unwrap(),
            b"pngdata"
        );
        assert!(staged_dir.join("Info.plist").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn walk_package_files_includes_file_symlinks_and_skips_dir_or_broken_symlinks() {
        let dir = TempDir::new().unwrap();
        let shared = dir.path().join("shared");
        let ios = dir.path().join("pkg/ios");
        fs::create_dir_all(&shared).unwrap();
        fs::create_dir_all(&ios).unwrap();
        fs::write(shared.join("Shared.swift"), "// shared\n").unwrap();
        fs::write(ios.join("Module.swift"), "// module\n").unwrap();
        std::os::unix::fs::symlink("../../shared/Shared.swift", ios.join("Shared.swift")).unwrap();
        std::os::unix::fs::symlink("../../shared/Nope.swift", ios.join("Missing.swift")).unwrap();
        std::os::unix::fs::symlink("..", ios.join("LoopDir")).unwrap();

        let files = walk_package_files(&ios).unwrap();
        assert_eq!(
            files,
            vec![ios.join("Module.swift"), ios.join("Shared.swift")]
        );
    }

    fn setup_sqlite_and_cxx_spm_demos(project_dir: &Path) -> (PathBuf, PathBuf) {
        let sqlite_pkg = project_dir.join("node_modules/expo-sqlite");
        fs::create_dir_all(sqlite_pkg.join("vendor/sqlite3")).unwrap();
        fs::create_dir_all(sqlite_pkg.join("ios")).unwrap();
        fs::write(
            sqlite_pkg.join("package.json"),
            r#"{"name":"expo-sqlite","version":"58.0.0"}"#,
        )
        .unwrap();
        fs::write(
            sqlite_pkg.join("vendor/sqlite3/sqlite3.h"),
            "#ifdef __cplusplus\nextern \"C\" {\n#endif\n#include <stdarg.h>\nint exsqlite3_open(void);\n#ifdef __cplusplus\n}\n#endif\n",
        )
        .unwrap();
        fs::write(
            sqlite_pkg.join("vendor/sqlite3/sqlite3.c"),
            "int exsqlite3_open(void) { return 0; }\n",
        )
        .unwrap();
        fs::write(
            sqlite_pkg.join("ios/SQLiteModule.swift"),
            "import ExpoSQLite_c\n",
        )
        .unwrap();
        fs::write(
            sqlite_pkg.join("spm.config.json"),
            r#"{"products":[{"name":"ExpoSQLite","targets":[{"type":"cpp","name":"ExpoSQLite_c","path":"vendor/sqlite3","pattern":"**/*.{cpp,c}","headerPattern":"**/*.h"},{"type":"swift","name":"ExpoSQLite","path":"ios","pattern":"**/*.swift","dependencies":["ExpoSQLite_c"]}]}]}"#,
        )
        .unwrap();

        let cxx_pkg = project_dir.join("node_modules/reanimated-demo");
        fs::create_dir_all(cxx_pkg.join("cpp")).unwrap();
        fs::write(
            cxx_pkg.join("cpp/Node.h"),
            "#pragma once\nnamespace facebook::react { struct Node {}; }\n",
        )
        .unwrap();
        fs::write(cxx_pkg.join("cpp/Node.cpp"), "int node = 1;\n").unwrap();
        fs::write(
            cxx_pkg.join("spm.config.json"),
            r#"{"products":[{"name":"ReanimatedDemo","targets":[{"type":"cpp","name":"ReanimatedDemo_cpp","path":"cpp","pattern":"**/*.cpp","headerPattern":"**/*.h"}]}]}"#,
        )
        .unwrap();
        (sqlite_pkg, cxx_pkg)
    }

    #[test]
    fn spm_cpp_target_omits_requires_cplusplus_for_pure_c_headers_and_keeps_it_for_cxx() {
        let h = PodFallbackHarness::new(&["expo-sqlite"], &["ExpoSQLite"]);
        let (sqlite_pkg, cxx_pkg) = setup_sqlite_and_cxx_spm_demos(&h.project_dir);
        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        let sqlite_cfg = read_spm_config(&sqlite_pkg.join("spm.config.json")).unwrap();
        emit_spm_product_targets(
            &ctx,
            &sqlite_pkg,
            "58.0.0",
            &sqlite_cfg.products[0],
            true,
            false,
            &mut out,
        )
        .unwrap();
        let cxx_cfg = read_spm_config(&cxx_pkg.join("spm.config.json")).unwrap();
        emit_spm_product_targets(
            &ctx,
            &cxx_pkg,
            "1.0.0",
            &cxx_cfg.products[0],
            false,
            false,
            &mut out,
        )
        .unwrap();

        let sqlite_mm = fs::read_to_string(
            h.app_root
                .path()
                .join("Sources/ExpoSQLite_c/include/module.modulemap"),
        )
        .unwrap();
        assert!(!sqlite_mm.contains("requires cplusplus"));
        let cxx_mm = fs::read_to_string(
            h.app_root
                .path()
                .join("Sources/ReanimatedDemo_cpp/include/module.modulemap"),
        )
        .unwrap();
        assert!(cxx_mm.contains("requires cplusplus"));
    }

    #[test]
    fn spm_swift_target_forwards_compiler_flags_as_xcc_and_swift_defines() {
        let h = PodFallbackHarness::new(&["expo-sqlite"], &["ExpoSQLite"]);
        let pkg_root = h.project_dir.join("node_modules/expo-sqlite");
        fs::create_dir_all(pkg_root.join("ios")).unwrap();
        fs::write(
            pkg_root.join("ios/SQLiteModule.swift"),
            "public struct SQLiteModule {}\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("spm.config.json"),
            r#"{"products":[{"name":"ExpoSQLite","targets":[{"type":"swift","name":"ExpoSQLite","path":"ios","pattern":"**/*.swift","compilerFlags":["-DSQLITE_ENABLE_SESSION=1","-DWITH_SQLITE_VEC","-Xcc","-UOLD_MACRO"]}]}]}"#,
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        let cfg = read_spm_config(&pkg_root.join("spm.config.json")).unwrap();
        emit_spm_product_targets(
            &ctx,
            &pkg_root,
            "58.0.0",
            &cfg.products[0],
            true,
            false,
            &mut out,
        )
        .unwrap();

        let target = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"ExpoSQLite\""))
            .unwrap();
        let (_, swift_settings) = target.split_once("swiftSettings:").unwrap();
        assert!(swift_settings.contains(r#""-Xcc","-DSQLITE_ENABLE_SESSION=1""#));
        assert_eq!(
            swift_settings
                .matches(r#""-DSQLITE_ENABLE_SESSION=1""#)
                .count(),
            1
        );
        assert!(swift_settings.contains(r#""-Xcc","-DWITH_SQLITE_VEC","-DWITH_SQLITE_VEC""#));
        assert!(swift_settings.contains(r#""-Xcc","-UOLD_MACRO""#));
        assert!(!swift_settings.contains(r#""-Xcc","-Xcc""#));
    }

    #[test]
    fn spm_objc_target_stages_glob_resources_between_sources_and_public_headers() {
        let h = PodFallbackHarness::new(&["react-native-svg"], &["RNSVG"]);
        let pkg_root = h.project_dir.join("node_modules/react-native-svg");
        let metal_dir = pkg_root.join("apple/Filters/MetalCI");
        fs::create_dir_all(&metal_dir).unwrap();
        fs::write(
            pkg_root.join("package.json"),
            r#"{"name":"react-native-svg","version":"15.0.0"}"#,
        )
        .unwrap();
        fs::write(
            metal_dir.join("RNSVGCustomFilter.h"),
            "#import <Foundation/Foundation.h>\n",
        )
        .unwrap();
        fs::write(metal_dir.join("RNSVGCustomFilter.mm"), "// stub\n").unwrap();
        fs::write(
            metal_dir.join("RNSVGArithmeticFilter.iphoneos.metallib"),
            b"metallib1",
        )
        .unwrap();
        fs::write(
            metal_dir.join("RNSVGCompositeXor.iphoneos.metallib"),
            b"metallib2",
        )
        .unwrap();
        fs::write(metal_dir.join("RNSVGIgnored.macos.metallib"), b"macos").unwrap();
        fs::write(
            pkg_root.join("spm.config.json"),
            r#"{"products":[{"name":"RNSVG","targets":[{"type":"objc","name":"RNSVG","path":"apple","pattern":"**/*.mm","resources":[{"path":"apple/Filters/MetalCI/*.iphoneos.metallib","rule":"copy"}]}]}]}"#,
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        let cfg = read_spm_config(&pkg_root.join("spm.config.json")).unwrap();
        emit_spm_product_targets(
            &ctx,
            &pkg_root,
            "15.0.0",
            &cfg.products[0],
            false,
            false,
            &mut out,
        )
        .unwrap();

        let target = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"RNSVG\""))
            .unwrap();
        let expected_clause = r#"sources: ["native"], resources: [.copy("_XdevResources/RNSVGArithmeticFilter.iphoneos.metallib"), .copy("_XdevResources/RNSVGCompositeXor.iphoneos.metallib")], publicHeadersPath: "include""#;
        assert!(
            target.contains(expected_clause),
            "unexpected target clause: {target}"
        );

        let staged_dir = h.app_root.path().join("Sources/RNSVG/_XdevResources");
        assert!(
            staged_dir
                .join("RNSVGArithmeticFilter.iphoneos.metallib")
                .is_file()
        );
        assert!(
            staged_dir
                .join("RNSVGCompositeXor.iphoneos.metallib")
                .is_file()
        );
        assert!(!staged_dir.join("RNSVGIgnored.macos.metallib").exists());
    }

    #[test]
    fn spm_swift_target_stages_safe_resources_and_skips_parent_traversal() {
        let h = PodFallbackHarness::new(&["expo-application"], &["ExpoApplication"]);
        let pkg_root = h.project_dir.join("node_modules/expo-application");
        fs::create_dir_all(pkg_root.join("ios")).unwrap();
        fs::write(
            pkg_root.join("package.json"),
            r#"{"name":"expo-application","version":"58.0.0"}"#,
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/ApplicationModule.swift"),
            "public struct ApplicationModule {}\n",
        )
        .unwrap();
        fs::write(pkg_root.join("ios/PrivacyInfo.xcprivacy"), "<plist/>\n").unwrap();
        fs::write(pkg_root.join("ios/Extra.txt"), "extra\n").unwrap();
        fs::write(h.project_dir.join("node_modules/secret.txt"), "escape\n").unwrap();
        fs::write(
            pkg_root.join("spm.config.json"),
            r#"{"products":[{"name":"ExpoApplication","targets":[{"type":"swift","name":"ExpoApplication","path":"ios","pattern":"**/*.swift","resources":[{"path":"ios/PrivacyInfo.xcprivacy","rule":"copy"},{"path":"ios/Extra.txt","rule":"process"},{"path":"../secret.txt","rule":"copy"}]}]}]}"#,
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        let cfg = read_spm_config(&pkg_root.join("spm.config.json")).unwrap();
        emit_spm_product_targets(
            &ctx,
            &pkg_root,
            "58.0.0",
            &cfg.products[0],
            true,
            false,
            &mut out,
        )
        .unwrap();

        let target = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"ExpoApplication\""))
            .unwrap();
        assert!(target.contains(
            r#"resources: [.copy("_XdevResources/PrivacyInfo.xcprivacy"), .process("_XdevResources/Extra.txt")], swiftSettings:"#
        ));
        let staged_dir = h
            .app_root
            .path()
            .join("Sources/ExpoApplication/_XdevResources");
        assert!(staged_dir.join("PrivacyInfo.xcprivacy").is_file());
        assert!(staged_dir.join("Extra.txt").is_file());
        assert!(!staged_dir.join("secret.txt").exists());
    }

    #[test]
    fn podspec_swift_target_honors_swift_version_6_language_mode() {
        let h = PodFallbackHarness::new(
            &["expo-metrics-demo", "expo-legacy-demo"],
            &["ExpoMetricsDemo", "ExpoLegacyDemo"],
        );
        let v6_dir = h.project_dir.join("node_modules/expo-metrics-demo/ios");
        fs::create_dir_all(&v6_dir).unwrap();
        fs::write(
            v6_dir.join("ExpoMetricsDemo.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'ExpoMetricsDemo'\n  s.version = '1.0.0'\n  s.swift_version = '6.0'\n  s.source_files = '**/*.swift'\nend\n",
        )
        .unwrap();
        fs::write(v6_dir.join("Metrics.swift"), "let re = /^expo\\..+/\n").unwrap();

        let v5_dir = h.project_dir.join("node_modules/expo-legacy-demo/ios");
        fs::create_dir_all(&v5_dir).unwrap();
        fs::write(
            v5_dir.join("ExpoLegacyDemo.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'ExpoLegacyDemo'\n  s.version = '1.0.0'\n  s.swift_version = '5.9'\n  s.source_files = '**/*.swift'\nend\n",
        )
        .unwrap();
        fs::write(v5_dir.join("Legacy.swift"), "public struct Legacy {}\n").unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(
            &ctx,
            v6_dir.parent().unwrap(),
            &v6_dir.join("ExpoMetricsDemo.podspec"),
            true,
            &mut out,
        )
        .unwrap();
        emit_podspec_fallback_targets(
            &ctx,
            v5_dir.parent().unwrap(),
            &v5_dir.join("ExpoLegacyDemo.podspec"),
            true,
            &mut out,
        )
        .unwrap();

        let v6_target = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"ExpoMetricsDemo\""))
            .unwrap();
        assert!(v6_target.contains(".swiftLanguageMode(.v6)"));
        assert!(!v6_target.contains(".swiftLanguageMode(.v5)"));

        let v5_target = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"ExpoLegacyDemo\""))
            .unwrap();
        assert!(v5_target.contains(".swiftLanguageMode(.v5)"));
        assert!(!v5_target.contains(".swiftLanguageMode(.v6)"));
    }

    #[test]
    fn write_objc_podspec_target_forwards_c_sources_so_sibling_includes_resolve() {
        let h = PodFallbackHarness::new(&["vendor-include-demo"], &["VendorIncludeDemo"]);
        let pkg_root = h.project_dir.join("node_modules/vendor-include-demo");
        let vendor_dir = pkg_root.join("vendor");
        fs::create_dir_all(&vendor_dir).unwrap();
        fs::write(
            pkg_root.join("VendorIncludeDemo.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'VendorIncludeDemo'\n  s.version = '1.0.0'\n  s.source_files = 'vendor/parser.c', 'vendor/scanner.c'\nend\n",
        )
        .unwrap();
        fs::write(
            vendor_dir.join("parser.c"),
            "int parse(void) { return 1; }\n",
        )
        .unwrap();
        fs::write(
            vendor_dir.join("scanner.c"),
            "#include \"schema.core.c\"\nint scan(void) { return core_val(); }\n",
        )
        .unwrap();
        fs::write(
            vendor_dir.join("schema.core.c"),
            "static int core_val(void) { return 42; }\n",
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("VendorIncludeDemo.podspec"),
            false,
            &mut out,
        )
        .unwrap();

        let staged_native = h.app_root.path().join("Sources/VendorIncludeDemo/native");
        let scanner_stub = fs::read_to_string(staged_native.join("vendor/scanner.c")).unwrap();
        let expected_src = vendor_dir.join("scanner.c");
        assert_eq!(
            scanner_stub,
            format!("#include {:?}\n", expected_src.to_string_lossy().as_ref())
        );
        assert!(!staged_native.join("vendor/schema.core.c").exists());
    }

    #[test]
    fn mixed_podspec_renames_swift_target_when_objc_uses_swift_package_at_import() {
        let h = PodFallbackHarness::new(&["math-markdown-demo"], &["MathMarkdownDemo"]);
        let pkg_root = h.project_dir.join("node_modules/math-markdown-demo");
        fs::create_dir_all(pkg_root.join("ios")).unwrap();
        fs::write(
            pkg_root.join("MathMarkdownDemo.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'MathMarkdownDemo'\n  s.version = '1.0.0'\n  s.source_files = 'ios/*.{h,m,swift}'\nend\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/Bridge.swift"),
            "@objc public class Bridge: NSObject {}\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/View.m"),
            "#if SWIFT_PACKAGE\n@import MathMarkdownDemoMath;\n#elif __has_include(\"MathMarkdownDemo-Swift.h\")\n#import \"MathMarkdownDemo-Swift.h\"\n#endif\n",
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("MathMarkdownDemo.podspec"),
            false,
            &mut out,
        )
        .unwrap();

        assert!(
            out.targets
                .iter()
                .any(|t| t.contains("name: \"MathMarkdownDemoMath\"")),
            "expected Swift target renamed to MathMarkdownDemoMath: {:?}",
            out.targets
        );
        let objc_target = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"MathMarkdownDemo\""))
            .unwrap();
        assert!(objc_target.contains("\"MathMarkdownDemoMath\""));
        let interop = fs::read_to_string(
            h.app_root
                .path()
                .join("Headers/SwiftInterop/MathMarkdownDemo-Swift.h"),
        )
        .unwrap();
        assert!(interop.contains("MathMarkdownDemoMath-Swift.h"));
    }

    #[test]
    fn base_swift_flags_define_rct_new_arch_enabled_for_swift_only() {
        let h = PodFallbackHarness::new(&["clerk-view-demo"], &["ClerkViewDemo"]);
        let pkg_root = h.project_dir.join("node_modules/clerk-view-demo");
        fs::create_dir_all(pkg_root.join("ios")).unwrap();
        fs::write(
            pkg_root.join("ClerkViewDemo.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'ClerkViewDemo'\n  s.version = '1.0.0'\n  s.source_files = 'ios/*.swift'\nend\n",
        )
        .unwrap();
        fs::write(pkg_root.join("ios/View.swift"), "public struct View {}\n").unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(
            &ctx,
            &pkg_root,
            &pkg_root.join("ClerkViewDemo.podspec"),
            true,
            &mut out,
        )
        .unwrap();

        let target = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"ClerkViewDemo\""))
            .unwrap();
        let (_, swift_settings) = target.split_once("swiftSettings:").unwrap();
        assert!(swift_settings.contains(r#""-DRCT_NEW_ARCH_ENABLED""#));
        assert!(!swift_settings.contains("-DRCT_NEW_ARCH_ENABLED=1"));
    }

    fn setup_dev_client_alias_fixture(project_dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let nm = project_dir.join("node_modules");
        let files = [
            (
                "expo-dev-menu-interface/package.json",
                r#"{"name":"expo-dev-menu-interface","version":"1.0.0"}"#,
            ),
            (
                "expo-dev-menu-interface/ios/expo-dev-menu-interface.podspec",
                "Pod::Spec.new do |s|\n  s.name = 'expo-dev-menu-interface'\n  s.version = '1.0.0'\n  s.header_dir = 'EXDevMenuInterface'\n  s.source_files = '**/*.swift'\nend\n",
            ),
            (
                "expo-dev-menu-interface/ios/Bridge.swift",
                "public protocol DevMenuBridge {}\n",
            ),
            (
                "expo-dev-menu/package.json",
                r#"{"name":"expo-dev-menu","version":"1.0.0"}"#,
            ),
            (
                "expo-dev-menu/ios/expo-dev-menu.podspec",
                "Pod::Spec.new do |s|\n  s.name = 'expo-dev-menu'\n  s.version = '1.0.0'\n  s.header_dir = 'EXDevMenu'\n  s.dependency 'expo-dev-menu-interface'\n  s.source_files = '**/*.{h,m,swift}'\n  s.pod_target_xcconfig = { 'OTHER_SWIFT_FLAGS' => '-DEX_DEV_MENU_ENABLED' }\nend\n",
            ),
            (
                "expo-dev-menu/ios/EXDevMenuAppInfo.h",
                "#import <Foundation/Foundation.h>\n@interface EXDevMenuAppInfo : NSObject\n@end\n",
            ),
            (
                "expo-dev-menu/ios/EXDevMenuAppInfo.m",
                "#import <EXDevMenu/EXDevMenu-Swift.h>\nint a = 1;\n",
            ),
            (
                "expo-dev-menu/ios/DevMenuManager.swift",
                "import EXDevMenuInterface\npublic class DevMenuManager {}\n",
            ),
            (
                "expo-dev-launcher/package.json",
                r#"{"name":"expo-dev-launcher","version":"1.0.0"}"#,
            ),
            (
                "expo-dev-launcher/expo-dev-launcher.podspec",
                "Pod::Spec.new do |s|\n  s.name = 'expo-dev-launcher'\n  s.version = '1.0.0'\n  s.header_dir = 'EXDevLauncher'\n  s.dependency 'expo-dev-menu-interface'\n  s.dependency 'expo-dev-menu'\n  s.dependency 'EXManifests'\n  s.source_files = 'ios/**/*.{h,m,swift}'\n  s.pod_target_xcconfig = { 'OTHER_SWIFT_FLAGS[config=*Debug*]' => '-DEX_DEV_CLIENT_NETWORK_INSPECTOR', 'OTHER_SWIFT_FLAGS[config=*Release*]' => '-DRELEASE_ONLY_FLAG' }\nend\n",
            ),
            (
                "expo-dev-launcher/ios/EXDevLauncherController.h",
                "#import <Foundation/Foundation.h>\n#import \"EXManifests-Swift.h\"\n@interface EXDevLauncherController : NSObject\n@end\n",
            ),
            (
                "expo-dev-launcher/ios/OwnCycle.h",
                "#import \"EXDevLauncher-Swift.h\"\n@interface OwnCycle : NSObject\n@end\n",
            ),
            (
                "expo-dev-launcher/ios/EXDevLauncherController.m",
                "@import EXDevMenu;\nint b = 1;\n",
            ),
            (
                "expo-dev-launcher/ios/LauncherModule.swift",
                "public class LauncherModule {}\n",
            ),
        ];
        for (rel, content) in files {
            let path = nm.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        (
            nm.join("expo-dev-menu-interface/ios"),
            nm.join("expo-dev-menu"),
            nm.join("expo-dev-launcher"),
        )
    }

    fn build_dev_client_manifests(
        iface_dir: &Path,
        menu_dir: &Path,
        launcher_dir: &Path,
    ) -> (ExpoAutolinkingManifest, RnAutolinkingManifest) {
        let expo_pod = |name: &str, dir: &Path| ExpoModuleEntry {
            package_name: name.to_owned(),
            package_version: "1.0.0".to_owned(),
            pods: vec![xdev_core::autolinking::ExpoPodEntry {
                pod_name: name.to_owned(),
                podspec_dir: dir.to_path_buf(),
            }],
            swift_module_names: Vec::new(),
            debug_only: true,
            modules: Vec::new(),
            app_delegate_subscribers: Vec::new(),
            react_delegate_handlers: Vec::new(),
        };
        let expo_manifest = ExpoAutolinkingManifest {
            modules: vec![
                expo_pod("expo-dev-menu", &menu_dir.join("ios")),
                expo_pod("expo-dev-launcher", launcher_dir),
            ],
        };
        let mut rn_manifest = RnAutolinkingManifest {
            dependencies: BTreeMap::new(),
        };
        rn_manifest.dependencies.insert(
            "expo-dev-menu-interface".to_owned(),
            RnDependencyEntry {
                name: Some("expo-dev-menu-interface".to_owned()),
                root: iface_dir.parent().unwrap().to_path_buf(),
                platforms: xdev_core::autolinking::RnDependencyPlatforms {
                    ios: Some(xdev_core::autolinking::RnIosPlatformConfig {
                        podspec_path: iface_dir.join("expo-dev-menu-interface.podspec"),
                        version: Some("1.0.0".to_owned()),
                    }),
                },
            },
        );
        (expo_manifest, rn_manifest)
    }

    fn assert_dev_client_alias_outputs(h: &PodFallbackHarness, out: &GeneratedTargetSet) {
        let menu_swift = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"EXDevMenu\""))
            .unwrap();
        assert!(menu_swift.contains("\"EXDevMenuInterface\""));
        assert!(menu_swift.contains("\"-DEX_DEV_MENU_ENABLED\""));
        assert!(
            h.app_root
                .path()
                .join("Headers/SwiftInterop/EXDevMenu/EXDevMenu-Swift.h")
                .is_file()
        );

        let launcher_swift = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"EXDevLauncher\""))
            .unwrap();
        assert!(launcher_swift.contains("\"EXDevMenuInterface\""));
        assert!(launcher_swift.contains("\"EXDevMenu\""));
        assert!(launcher_swift.contains("\"-DEX_DEV_CLIENT_NETWORK_INSPECTOR\""));
        assert!(!launcher_swift.contains("\"-DRELEASE_ONLY_FLAG\""));

        let bridge = fs::read_to_string(
            h.app_root
                .path()
                .join("Bridges/EXDevLauncher_Bridge.modulemap"),
        )
        .unwrap();
        assert!(bridge.contains("EXDevLauncherController.h"));
        assert!(!bridge.contains("OwnCycle.h"));
    }

    #[test]
    fn podspec_header_dir_renames_dev_client_targets_allows_upstream_swift_header_and_forwards_flags()
     {
        let mut h = PodFallbackHarness::new(
            &[
                "expo-dev-menu-interface",
                "expo-dev-menu",
                "expo-dev-launcher",
            ],
            &[
                "expo-dev-menu-interface",
                "expo-dev-menu",
                "expo-dev-launcher",
                "EXManifests",
            ],
        );
        let (iface_dir, menu_dir, launcher_dir) = setup_dev_client_alias_fixture(&h.project_dir);
        let (expo_manifest, rn_manifest) =
            build_dev_client_manifests(&iface_dir, &menu_dir, &launcher_dir);
        let disc_ctx = PodAliasDiscoveryContext {
            project_dir: &h.project_dir,
            app_root: h.app_root.path(),
            project_ios_dir: None,
            ruby_bin: None,
            autolinking_root: None,
            configuration: BuildConfiguration::Debug,
            installed_rn_packages: &h.installed,
        };
        let aliases =
            discover_podspec_target_aliases(&disc_ctx, &expo_manifest, &rn_manifest).unwrap();
        assert_eq!(
            aliases.get("expo-dev-menu-interface").unwrap(),
            &vec!["EXDevMenuInterface".to_owned()]
        );
        assert_eq!(
            aliases.get("expo-dev-menu").unwrap(),
            &vec!["EXDevMenu".to_owned(), "expo-dev-menu".to_owned()]
        );
        h.pod_aliases = aliases;

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        let iface_deps = emit_podspec_fallback_targets(
            &ctx,
            iface_dir.parent().unwrap(),
            &iface_dir.join("expo-dev-menu-interface.podspec"),
            false,
            &mut out,
        )
        .unwrap();
        let menu_deps = emit_podspec_fallback_targets(
            &ctx,
            &menu_dir,
            &menu_dir.join("ios/expo-dev-menu.podspec"),
            true,
            &mut out,
        )
        .unwrap();
        let launcher_deps = emit_podspec_fallback_targets(
            &ctx,
            &launcher_dir,
            &launcher_dir.join("expo-dev-launcher.podspec"),
            true,
            &mut out,
        )
        .unwrap();
        assert_eq!(iface_deps, vec!["EXDevMenuInterface"]);
        assert_eq!(menu_deps, vec!["EXDevMenu", "expo-dev-menu"]);
        assert_eq!(launcher_deps, vec!["EXDevLauncher", "expo-dev-launcher"]);
        assert_dev_client_alias_outputs(&h, &out);
    }

    fn write_underlying_launcher_fixture(launcher_dir: &Path) {
        let files = [
            (
                "ios/EXDevLauncherController.h",
                "#import <Foundation/Foundation.h>\n#import \"EXUpdatesInterface-Swift.h\"\n@class LauncherModule;\n@interface EXDevLauncherController : NSObject\n@property (nonatomic, weak) LauncherModule *delegate;\n@end\n",
            ),
            (
                "ios/LauncherModule.swift",
                "@objc public class LauncherModule: NSObject {}\n",
            ),
            (
                "ios/EXDevLauncherManifestParser.h",
                "#import <Foundation/Foundation.h>\n@import EXManifests;\n@interface EXDevLauncherManifestParser : NSObject\n@end\n",
            ),
            (
                "expo-dev-launcher.podspec",
                "Pod::Spec.new do |s|\n  s.name = 'expo-dev-launcher'\n  s.version = '1.0.0'\n  s.header_dir = 'EXDevLauncher'\n  s.dependency 'expo-dev-menu-interface'\n  s.dependency 'expo-dev-menu'\n  s.dependency 'EXManifests'\n  s.dependency 'EXUpdatesInterface'\n  s.source_files = 'ios/**/*.{h,m,swift}'\nend\n",
            ),
        ];
        for (rel, body) in files {
            fs::write(launcher_dir.join(rel), body).unwrap();
        }
    }

    fn assert_underlying_bridge_and_modulemaps(h: &PodFallbackHarness, out: &GeneratedTargetSet) {
        let underlying_map =
            fs::read_to_string(h.app_root.path().join("Bridges/EXDevLauncher.modulemap")).unwrap();
        assert!(underlying_map.contains("module EXDevLauncher {"));
        assert!(underlying_map.contains("EXDevLauncherController.h"));
        assert!(underlying_map.contains("EXDevLauncherManifestParser.h"));
        assert!(
            !h.app_root
                .path()
                .join("Bridges/EXDevLauncher_Bridge.modulemap")
                .exists()
        );
        assert!(!h.app_root.path().join("Bridges/Headers").exists());

        let staged_swift = fs::read_to_string(
            h.app_root
                .path()
                .join("Sources/EXDevLauncher/ios/LauncherModule.swift"),
        )
        .unwrap();
        assert!(!staged_swift.contains("import EXDevLauncher"));

        let launcher_swift = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"EXDevLauncher\""))
            .unwrap();
        assert!(launcher_swift.contains("\"-import-underlying-module\""));
        assert!(launcher_swift.contains("Bridges/EXDevLauncher.modulemap"));
        assert!(launcher_swift.contains("GeneratedModuleMaps-iphoneos/EXManifests.modulemap"));
        assert!(
            launcher_swift.contains("GeneratedModuleMaps-iphoneos/EXUpdatesInterface.modulemap")
        );
        assert!(
            launcher_swift.contains("Bridges/EXDevMenu_Bridge.modulemap\"])], linkerSettings:")
        );
        assert!(!launcher_swift.contains("]))"));

        let app_flags = out.app_swift_flags.join(" ");
        assert!(app_flags.contains("Bridges/EXDevLauncher.modulemap"));
        assert!(app_flags.contains("Bridges/EXDevMenu_Bridge.modulemap"));
        assert!(app_flags.contains("GeneratedModuleMaps-iphoneos/EXManifests.modulemap"));
        assert!(!app_flags.contains("-import-underlying-module"));
    }

    #[test]
    fn podspec_underlying_bridge_resolves_swift_forward_decls_and_dep_modulemaps() {
        let mut h = PodFallbackHarness::new(
            &[
                "expo-dev-menu-interface",
                "expo-dev-menu",
                "expo-dev-launcher",
            ],
            &[
                "expo-dev-menu-interface",
                "expo-dev-menu",
                "expo-dev-launcher",
                "EXManifests",
                "EXUpdatesInterface",
            ],
        );
        let (iface_dir, menu_dir, launcher_dir) = setup_dev_client_alias_fixture(&h.project_dir);
        write_underlying_launcher_fixture(&launcher_dir);
        let (expo_manifest, rn_manifest) =
            build_dev_client_manifests(&iface_dir, &menu_dir, &launcher_dir);
        let disc_ctx = PodAliasDiscoveryContext {
            project_dir: &h.project_dir,
            app_root: h.app_root.path(),
            project_ios_dir: None,
            ruby_bin: None,
            autolinking_root: None,
            configuration: BuildConfiguration::Debug,
            installed_rn_packages: &h.installed,
        };
        h.pod_aliases =
            discover_podspec_target_aliases(&disc_ctx, &expo_manifest, &rn_manifest).unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(
            &ctx,
            &launcher_dir,
            &launcher_dir.join("expo-dev-launcher.podspec"),
            true,
            &mut out,
        )
        .unwrap();
        emit_podspec_fallback_targets(
            &ctx,
            &menu_dir,
            &menu_dir.join("ios/expo-dev-menu.podspec"),
            true,
            &mut out,
        )
        .unwrap();
        out.app_dependencies = vec!["EXDevLauncher".to_owned(), "EXDevMenu".to_owned()];
        propagate_swift_bridge_flags(&mut out);
        assert_underlying_bridge_and_modulemaps(&h, &out);
    }

    #[test]
    fn adapt_swift_future_ios_availability_gates_compiler_guarded_newer_sdk_block() {
        let src = concat!(
            "#if os(iOS) && compiler(>=6.4)\n",
            "    if #available(iOS 27.1, *) {\n",
            "      axisBehavior(.verticalPreferred)\n",
            "    } else {\n",
            "      self\n",
            "    }\n",
            "#endif\n",
            "#if os(iOS) && compiler(>=6.0)\n",
            "    if #available(iOS 26.0, *) {\n",
            "      sharedBackgroundVisibility(.hidden)\n",
            "    }\n",
            "#endif\n",
        );
        let adapted = adapt_swift_future_ios_availability(src, Some("27.0"));
        assert!(adapted.contains("#if false // xdev: requires iOS 27.1+ SDK (active SDK 27.0)"));
        assert!(adapted.contains("#if os(iOS) && compiler(>=6.0)"));
        assert_eq!(
            adapt_swift_future_ios_availability(src, Some("27.1")).as_ref(),
            src
        );
    }

    fn build_dual_expo_rn_manifests(
        h: &PodFallbackHarness,
    ) -> (ExpoAutolinkingManifest, RnAutolinkingManifest) {
        let media_dir = h.project_dir.join("node_modules/expo-media-library");
        let rn_dir = h.project_dir.join("node_modules/rn-only-pkg");
        fs::create_dir_all(media_dir.join("ios")).unwrap();
        fs::create_dir_all(rn_dir.join("ios")).unwrap();
        fs::write(
            media_dir.join("spm.config.json"),
            r#"{"products":[{"name":"ExpoMediaLibrary","targets":[{"type":"swift","name":"ExpoMediaLibrary","path":"ios","pattern":"**/*.swift"}]}]}"#,
        )
        .unwrap();
        fs::write(
            media_dir.join("ios/MediaLibraryModule.swift"),
            "public final class MediaLibraryModule {}\n",
        )
        .unwrap();
        fs::write(
            media_dir.join("ios/ExpoMediaLibrary.podspec"),
            "Pod::Spec.new { |s| s.name = 'ExpoMediaLibrary'\ns.module_name = 'CustomMediaLib'\ns.source_files = '**/*.swift' }\n",
        )
        .unwrap();
        fs::write(
            rn_dir.join("spm.config.json"),
            r#"{"products":[{"name":"RnOnlyLib","targets":[{"type":"swift","name":"RnOnlyLib","path":"ios","pattern":"**/*.swift"}]}]}"#,
        )
        .unwrap();
        fs::write(
            rn_dir.join("ios/RnOnly.swift"),
            "public final class RnOnly {}\n",
        )
        .unwrap();

        let mut deps = BTreeMap::new();
        for (name, root, podspec) in [
            (
                "expo-media-library",
                &media_dir,
                media_dir.join("ios/ExpoMediaLibrary.podspec"),
            ),
            ("rn-only-pkg", &rn_dir, rn_dir.join("ios/RnOnlyLib.podspec")),
        ] {
            deps.insert(
                name.to_owned(),
                RnDependencyEntry {
                    root: root.clone(),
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
        let expo_manifest = ExpoAutolinkingManifest {
            modules: vec![ExpoModuleEntry {
                package_name: "expo-media-library".to_owned(),
                package_version: "58.0.12".to_owned(),
                pods: vec![xdev_core::autolinking::ExpoPodEntry {
                    pod_name: "ExpoMediaLibrary".to_owned(),
                    podspec_dir: media_dir.join("ios"),
                }],
                swift_module_names: Vec::new(),
                debug_only: false,
                modules: Vec::new(),
                app_delegate_subscribers: Vec::new(),
                react_delegate_handlers: Vec::new(),
            }],
        };
        (expo_manifest, RnAutolinkingManifest { dependencies: deps })
    }

    #[test]
    fn prepare_rn_library_targets_skips_expo_managed_packages_and_aliases() {
        let h = PodFallbackHarness::new(
            &["expo-media-library", "rn-only-pkg"],
            &["expo-media-library", "rn-only-pkg"],
        );
        let (expo_manifest, rn_manifest) = build_dual_expo_rn_manifests(&h);
        let ctx = h.ctx();
        let skip = BTreeSet::from(["expo-media-library".to_owned()]);
        let generated = prepare_rn_library_targets(&ctx, &rn_manifest, None, &skip).unwrap();
        assert_eq!(generated.app_dependencies, vec!["RnOnlyLib".to_owned()]);
        let joined = generated.targets.join("\n");
        assert!(!joined.contains("ExpoMediaLibrary"));
        assert!(joined.contains("RnOnlyLib"));

        let disc_ctx = PodAliasDiscoveryContext {
            project_dir: &h.project_dir,
            app_root: h.app_root.path(),
            project_ios_dir: None,
            ruby_bin: None,
            autolinking_root: None,
            configuration: BuildConfiguration::Debug,
            installed_rn_packages: &h.installed,
        };
        let aliases =
            collect_podspec_alias_candidates(&disc_ctx, &expo_manifest, &rn_manifest).unwrap();
        assert_eq!(aliases, Vec::new());
    }

    #[test]
    fn renders_spm_package_clauses_across_requirement_forms() {
        let cases = [
            (
                r#"{"url":"https://github.com/a/b.git","productName":"B","version":{"exact":"1.2.3"}}"#,
                r#".package(url: "https://github.com/a/b.git", exact: "1.2.3")"#,
            ),
            (
                r#"{"url":"https://github.com/a/b.git","productName":"B","version":{"from":"2.0.0"}}"#,
                r#".package(url: "https://github.com/a/b.git", from: "2.0.0")"#,
            ),
            (
                r#"{"url":"https://github.com/a/b.git","productName":"B","version":{"revision":"deadbeef"}}"#,
                r#".package(url: "https://github.com/a/b.git", revision: "deadbeef")"#,
            ),
            (
                r#"{"url":"https://github.com/a/b.git","productName":"B","version":{"branch":"release"}}"#,
                r#".package(url: "https://github.com/a/b.git", branch: "release")"#,
            ),
            (
                r#"{"url":"https://github.com/a/b.git","productName":"B","exact":"0.9.0"}"#,
                r#".package(url: "https://github.com/a/b.git", exact: "0.9.0")"#,
            ),
            (
                r#"{"url":"https://github.com/a/b.git","productName":"B","from":"0.8.0"}"#,
                r#".package(url: "https://github.com/a/b.git", from: "0.8.0")"#,
            ),
        ];
        for (json, expected) in cases {
            let pkg: SpmPackageDep = serde_json::from_str(json).unwrap();
            assert_eq!(render_spm_package_clause(&pkg), expected);
        }
    }

    #[test]
    fn emits_spm_target_dependencies_as_product_clauses_with_gate_and_package_name() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg_root = h.project_dir.join("node_modules/expo-image-mock");
        fs::create_dir_all(pkg_root.join("ios")).unwrap();
        fs::write(
            pkg_root.join("ios/MockImage.swift"),
            "internal import SDWebImage\npublic struct MockImage {}\n",
        )
        .unwrap();
        let product: SpmProduct = serde_json::from_str(
            r#"{
                "name": "MockImage",
                "spmPackages": [
                    {
                        "url": "https://github.com/SDWebImage/SDWebImage.git",
                        "productName": "SDWebImage",
                        "version": { "exact": "5.21.6" }
                    },
                    {
                        "url": "https://github.com/SDWebImage/libavif-Xcode.git",
                        "productName": "libavif",
                        "packageName": "CustomAvifPkg",
                        "version": { "exact": "1.0.0" }
                    },
                    {
                        "url": "https://github.com/SDWebImage/libdav1d-Xcode.git",
                        "productName": "libdav1d",
                        "version": { "exact": "1.2.0" },
                        "autolinkWhen": { "podfileProperty": "mock.disable-dav1d", "disabledValue": "true" }
                    }
                ],
                "targets": [{
                    "type": "swift",
                    "name": "MockImage",
                    "path": "ios",
                    "dependencies": ["ExpoModulesCore", "SDWebImage", "libavif", "libdav1d"]
                }]
            }"#,
        )
        .unwrap();
        fs::create_dir_all(h.project_dir.join("ios")).unwrap();
        fs::write(
            h.project_dir.join("ios/Podfile.properties.json"),
            r#"{"mock.disable-dav1d":"true"}"#,
        )
        .unwrap();
        let mut ctx = h.ctx();
        let ios_dir = h.project_dir.join("ios");
        ctx.project_ios_dir = Some(&ios_dir);
        let mut out = GeneratedTargetSet::default();
        emit_spm_product_targets(&ctx, &pkg_root, "1.0.0", &product, true, true, &mut out).unwrap();
        let target = out.targets.join("\n");
        assert!(target.contains(r#".product(name: "SDWebImage", package: "SDWebImage")"#));
        assert!(target.contains(r#".product(name: "libavif", package: "CustomAvifPkg")"#));
        assert!(!target.contains("libdav1d"));
        let rendered_swift =
            fs::read_to_string(h.app_root.path().join("Sources/MockImage/MockImage.swift"))
                .unwrap();
        assert!(
            !rendered_swift
                .lines()
                .any(|line| line == "import SDWebImage")
        );
        assert!(rendered_swift.contains("internal import SDWebImage"));
    }

    fn sample_patched_avif_dep() -> SpmPackageDep {
        serde_json::from_str(
            r#"{
                "url": "https://github.com/SDWebImage/libavif-Xcode.git",
                "productName": "libavif",
                "version": { "exact": "1.0.0" },
                "manifestPatches": [{ "find": "libaom", "replace": "libdav1d" }],
                "variants": [{
                    "name": "core",
                    "when": { "podfileProperty": "flag", "equals": "true" },
                    "manifestPatches": [{ "find": "dependencies: [\"libaom\"]", "replace": "dependencies: []" }]
                }]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn stages_patched_spm_package_offline_and_uses_warm_cache() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = sample_patched_avif_dep();
        let mut clones = 0usize;
        let fake_manifest = concat!(
            "let p = Package(name: \"libavif\", ",
            "dependencies: [.package(url: \"https://github.com/SDWebImage/libdav1d-Xcode.git\", from: \"1.2.0\")], ",
            "targets: [.target(name: \"libavif\", dependencies: [\"libaom\"])])",
        );
        let overrides =
            BTreeMap::from([("libdav1d-xcode".to_owned(), "../libdav1d-Xcode".to_owned())]);
        let clause = ensure_patched_spm_package_with_cloner(
            &h.app_root,
            &pkg,
            "libavif-Xcode",
            None,
            &pkg.manifest_patches,
            &overrides,
            |_url, _exact, staging| {
                clones += 1;
                fs::create_dir_all(staging).unwrap();
                fs::write(staging.join("Package.swift"), fake_manifest).unwrap();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            clause,
            r#".package(path: "PatchedPackages/default/libavif-Xcode")"#
        );
        assert_eq!(clones, 1);
        let staged_manifest = fs::read_to_string(
            h.app_root
                .path()
                .join("PatchedPackages/default/libavif-Xcode/Package.swift"),
        )
        .unwrap();
        assert!(staged_manifest.contains("libdav1d"));
        assert!(staged_manifest.contains(r#".package(path: "../libdav1d-Xcode")"#));
        assert!(!staged_manifest.contains("https://github.com/SDWebImage/libdav1d-Xcode.git"));

        let cached_clause = ensure_patched_spm_package_with_cloner(
            &h.app_root,
            &pkg,
            "libavif-Xcode",
            None,
            &pkg.manifest_patches,
            &overrides,
            |_url, _exact, _staging| {
                Err(XdevError::new(ErrorCode::IoError, "should use warm cache"))
            },
        )
        .unwrap();
        assert_eq!(cached_clause, clause);
    }

    #[test]
    fn changing_sibling_overrides_invalidates_patched_spm_stamp() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = sample_patched_avif_dep();
        let mut clones = 0usize;
        let fake_manifest = r#"let p = Package(name: "libavif", dependencies: ["libaom"])"#;
        let first = BTreeMap::from([("libdav1d-xcode".to_owned(), "../libdav1d-Xcode".to_owned())]);
        let second = BTreeMap::from([(
            "libdav1d-xcode".to_owned(),
            "../other-libdav1d-Xcode".to_owned(),
        )]);
        for overrides in [&first, &second] {
            ensure_patched_spm_package_with_cloner(
                &h.app_root,
                &pkg,
                "libavif-Xcode",
                None,
                &pkg.manifest_patches,
                overrides,
                |_url, _exact, staging| {
                    clones += 1;
                    fs::create_dir_all(staging).unwrap();
                    fs::write(staging.join("Package.swift"), fake_manifest).unwrap();
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(clones, 2);
    }

    #[test]
    fn stages_patched_spm_variant_and_rejects_traversal_segments() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = sample_patched_avif_dep();
        let fake_manifest = r#"let p = Package(name: "libavif", dependencies: ["libaom"])"#;
        let props = BTreeMap::from([("flag".to_owned(), "true".to_owned())]);
        let (variant, var_patches) = pkg.active_manifest_patches(&props).unwrap();
        let empty_overrides = BTreeMap::new();
        let var_clause = ensure_patched_spm_package_with_cloner(
            &h.app_root,
            &pkg,
            "libavif-Xcode",
            variant,
            var_patches,
            &empty_overrides,
            |_url, _exact, staging| {
                fs::create_dir_all(staging).unwrap();
                fs::write(staging.join("Package.swift"), fake_manifest).unwrap();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            var_clause,
            r#".package(path: "PatchedPackages/core/libavif-Xcode")"#
        );

        for bad_id in ["..", "a/b", ""] {
            let err = ensure_patched_spm_package_with_cloner(
                &h.app_root,
                &pkg,
                bad_id,
                None,
                &pkg.manifest_patches,
                &empty_overrides,
                |_url, _exact, _staging| Ok(()),
            )
            .unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidManifest);
        }
    }

    #[test]
    fn deduplicates_remote_package_clauses_with_path_and_exact_priority() {
        let clauses = BTreeSet::from([
            r#".package(url: "https://github.com/SDWebImage/libavif-Xcode.git", exact: "1.0.0")"#
                .to_owned(),
            r#".package(path: "PatchedPackages/default/libavif-Xcode")"#.to_owned(),
            r#".package(url: "https://github.com/SDWebImage/SDWebImage.git", from: "5.21.0")"#
                .to_owned(),
            r#".package(url: "https://github.com/SDWebImage/sdwebimage.git", exact: "5.21.6")"#
                .to_owned(),
            r#".package(url: "https://github.com/airbnb/lottie-spm.git", from: "4.5.0")"#
                .to_owned(),
        ]);
        let deduped = deduplicate_remote_package_clauses(&clauses);
        assert_eq!(
            deduped,
            vec![
                r#".package(path: "PatchedPackages/default/libavif-Xcode")"#.to_owned(),
                r#".package(url: "https://github.com/SDWebImage/sdwebimage.git", exact: "5.21.6")"#
                    .to_owned(),
                r#".package(url: "https://github.com/airbnb/lottie-spm.git", from: "4.5.0")"#
                    .to_owned(),
            ]
        );
    }

    #[test]
    fn is_excluded_matches_globs_and_directory_prefixes() {
        let root = Path::new("/pkg/ios");
        let excludes = vec!["Tests".to_owned(), "*.podspec".to_owned()];
        assert!(is_excluded(root, &root.join("Tests/Foo.swift"), &excludes));
        assert!(is_excluded(root, &root.join("ExpoFoo.podspec"), &excludes));
        assert!(!is_excluded(
            root,
            &root.join("TestsHelper.swift"),
            &excludes
        ));
        assert!(!is_excluded(root, &root.join("Main.swift"), &excludes));
    }

    #[test]
    fn header_requires_cplusplus_ignores_guarded_cplusplus_blocks() {
        let dir = TempDir::new().unwrap();
        let guarded = dir.path().join("Guarded.h");
        fs::write(
            &guarded,
            "#pragma once\n#ifdef __cplusplus\n#include <react/renderer/core/Props.h>\nnamespace expo {}\n#endif\nvoid objc_api(void);\n",
        )
        .unwrap();
        assert!(!header_requires_cplusplus(&guarded));

        let unguarded = dir.path().join("Unguarded.h");
        fs::write(&unguarded, "namespace expo { struct X {}; }\n").unwrap();
        assert!(header_requires_cplusplus(&unguarded));

        let hpp = dir.path().join("Native.hpp");
        fs::write(&hpp, "void c_only_decl(void);\n").unwrap();
        assert!(header_requires_cplusplus(&hpp));
    }

    fn write_source_expo_core_files(pkg: &Path) {
        for rel in [
            "common/cpp/fabric",
            "common/cpp/include/ExpoModulesCore",
            "ios/ExpoModulesCoreObjC/include/ExpoModulesCore",
            "ios/ExpoModulesCore",
        ] {
            fs::create_dir_all(pkg.join(rel)).unwrap();
        }
        for (rel, body) in [
            ("package.json", r#"{"name":"expo-modules-core"}"#),
            ("common/cpp/EventEmitter.cpp", "int skipped_cpp = 1;\n"),
            ("common/cpp/PrivateHeader.h", "namespace priv {}\n"),
            ("common/cpp/fabric/ViewProps.cpp", "int fabric_cpp = 1;\n"),
            (
                "common/cpp/include/ExpoModulesCore/ExpoViewProps.h",
                "#ifdef __cplusplus\nnamespace expo { class ExpoViewProps {}; }\n#endif\n",
            ),
            (
                "ios/ExpoModulesCoreObjC/Helper.mm",
                "int objc_helper = 1;\n",
            ),
            ("ios/ExpoModulesCoreObjC/PrivateObjC.h", "// private\n"),
            (
                "ios/ExpoModulesCoreObjC/include/ExpoModulesCore/EXDefines.h",
                "#define EX_EXPORT 1\n",
            ),
            (
                "ios/ExpoModulesCoreObjC/include/ExpoModulesCore/EXModuleRegistryAdapter.h",
                "@protocol RCTBridgeModule;\n",
            ),
            (
                "ios/ExpoModulesCoreObjC/include/ExpoModulesCore/SwiftUIViewProps.h",
                "#ifdef __cplusplus\n#include <ExpoModulesCore/ExpoViewProps.h>\n#endif\n",
            ),
            (
                "ios/ExpoModulesCore/AppContext.swift",
                "public final class AppContext {}\n",
            ),
            ("ios/ExpoModulesCore/Swift.h", "// swift interop\n"),
        ] {
            fs::write(pkg.join(rel), body).unwrap();
        }
    }

    fn setup_source_expo_core_fixture(root: &Path) -> (PathBuf, ExpoAutolinkingManifest) {
        let pkg = root.join("proj/node_modules/expo-modules-core");
        write_source_expo_core_files(&pkg);
        fs::write(
            pkg.join("Package.swift"),
            r#"// swift-tools-version: 6.2
import PackageDescription
let package = Package(name: "expo-modules-core", targets: [
  .target(name: "ExpoModulesCore_common_cpp", path: "common/cpp", sources: ["fabric"], publicHeadersPath: "include"),
  .target(name: "ExpoModulesCoreObjC", path: "ios/ExpoModulesCoreObjC", publicHeadersPath: "include"),
  .target(name: "ExpoModulesCore", path: "ios/ExpoModulesCore")
])"#,
        )
        .unwrap();
        fs::write(
            pkg.join("spm.config.json"),
            r#"{ "products": [{
                "name": "ExpoModulesCore",
                "swiftLanguageVersions": ["6.0"],
                "excludeFromUmbrella": ["EXModuleRegistryAdapter.h"],
                "targets": [
                  { "type": "cpp", "name": "ExpoModulesCore_common_cpp", "dependencies": [] },
                  { "type": "cpp", "name": "ExpoModulesCoreObjC", "dependencies": ["ExpoModulesCore_common_cpp"] },
                  { "type": "swift", "name": "ExpoModulesCore", "dependencies": ["ExpoModulesCore_common_cpp", "ExpoModulesCoreObjC"] }
                ]
            }]}"#,
        )
        .unwrap();
        let manifest = ExpoAutolinkingManifest {
            modules: vec![ExpoModuleEntry {
                package_name: "expo-modules-core".to_owned(),
                package_version: "58.1.0".to_owned(),
                pods: vec![xdev_core::autolinking::ExpoPodEntry {
                    pod_name: "ExpoModulesCore".to_owned(),
                    podspec_dir: pkg.clone(),
                }],
                swift_module_names: Vec::new(),
                debug_only: false,
                modules: Vec::new(),
                app_delegate_subscribers: Vec::new(),
                react_delegate_handlers: Vec::new(),
            }],
        };
        (pkg, manifest)
    }

    #[test]
    fn emits_source_expo_modules_core_with_package_swift_layouts() {
        let mut h = PodFallbackHarness::new(&[], &[]);
        h.core_fw.expo_core = None;
        let (_pkg, manifest) = setup_source_expo_core_fixture(h.dir.path());
        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        podspec_context(&ctx)
            .with_resolver(|resolver| {
                emit_expo_modules_core_companions(resolver, &ctx, &manifest.modules[0], &mut out)
            })
            .unwrap();

        assert_eq!(out.app_dependencies, vec!["ExpoModulesCore"]);
        let joined = out.targets.join("\n");
        for name in [
            "ExpoModulesCore_common_cpp",
            "ExpoModulesCoreObjC",
            "ExpoModulesCore",
        ] {
            assert!(joined.contains(&format!("name: {name:?}")));
        }
        let app = h.app_root.path();
        assert!(
            app.join("Sources/ExpoModulesCore_common_cpp/native/fabric/ViewProps.cpp")
                .is_file()
        );
        assert!(
            !app.join("Sources/ExpoModulesCore_common_cpp/native/EventEmitter.cpp")
                .exists()
        );
        assert!(
            !app.join("Sources/ExpoModulesCore_common_cpp/include/PrivateHeader.h")
                .exists()
        );
        assert!(
            !app.join("Sources/ExpoModulesCoreObjC/include/PrivateObjC.h")
                .exists()
        );
        assert!(
            app.join("Headers/ExpoModulesCore/ExpoViewProps.h")
                .is_file()
        );
        assert!(app.join("Headers/ExpoModulesCore/EXDefines.h").is_file());
        assert!(app.join("Headers/ExpoModulesCore/Swift.h").is_file());
        assert!(
            app.join("Headers/SwiftInterop/ExpoModulesCore/ExpoModulesCore-Swift.h")
                .is_file()
        );

        let mmap =
            fs::read_to_string(app.join("Sources/ExpoModulesCoreObjC/include/module.modulemap"))
                .unwrap();
        assert!(mmap.contains("exclude header \"ExpoModulesCore/EXModuleRegistryAdapter.h\""));
        assert!(!mmap.contains("requires cplusplus"));
        let app_swift =
            fs::read_to_string(app.join("Sources/ExpoModulesCore/AppContext.swift")).unwrap();
        assert!(
            !app_swift
                .lines()
                .any(|line| line == "import ExpoModulesCore")
        );
        let reexports =
            fs::read_to_string(app.join("Sources/ExpoModulesCore/_XdevExports.swift")).unwrap();
        assert_eq!(reexports, "@_exported public import ExpoModulesCoreObjC\n");
        assert!(!reexports.contains("ExpoModulesCore_common_cpp"));

        let bootstrap = render_expo_bootstrap_snippets(&ctx, &app.join("Headers"), false)
            .targets
            .join("\n");
        assert!(
            bootstrap.contains("name: \"Expo_ObjC\"") && bootstrap.contains("\"ExpoModulesCore\"")
        );
    }

    #[test]
    fn emit_spm_framework_target_registers_binary_target_from_sibling_npm_package() {
        let h = PodFallbackHarness::new(&[], &[]);
        let nm = h.project_dir.join("node_modules");
        let skia_pkg = nm.join("@shopify/react-native-skia");
        fs::create_dir_all(skia_pkg.join("apple")).unwrap();
        fs::write(
            skia_pkg.join("apple/RNSkia.m"),
            "#import <Foundation/Foundation.h>\n",
        )
        .unwrap();
        let apple_ios_pkg = nm.join("react-native-skia-apple-ios");
        let xcfw = apple_ios_pkg.join("libs/libskia.xcframework");
        fs::create_dir_all(&xcfw).unwrap();
        fs::write(apple_ios_pkg.join("package.json"), "{}\n").unwrap();
        fs::write(xcfw.join("Info.plist"), "<plist/>\n").unwrap();

        let prod: SpmProduct = serde_json::from_str(
            r#"{
                "name": "RNSkia",
                "targets": [
                    {
                        "type": "framework",
                        "name": "libskia",
                        "package": "react-native-skia-apple-ios",
                        "path": "libs/libskia.xcframework"
                    },
                    {
                        "type": "objc",
                        "name": "RNSkia",
                        "path": "apple",
                        "pattern": "**/*.m",
                        "dependencies": ["libskia"]
                    }
                ]
            }"#,
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_spm_product_targets(&ctx, &skia_pkg, "2.14.0", &prod, false, false, &mut out).unwrap();

        assert_eq!(
            out.binary_targets.get("libskia"),
            Some(&fs::canonicalize(&xcfw).unwrap())
        );
        let joined = out.targets.join("\n");
        assert!(!joined.contains(r#".target(name: "libskia""#));
        assert!(joined.contains(r#"name: "RNSkia""#));
        assert!(joined.contains(r#""libskia""#));
        assert!(!h.app_root.path().join("Sources/libskia").exists());
    }

    #[test]
    fn emit_spm_framework_target_rejects_traversal_and_missing_xcframework() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg_root = h.project_dir.join("node_modules/demo-pkg");
        let sibling = h.project_dir.join("node_modules/demo-binaries");
        fs::create_dir_all(&pkg_root).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("package.json"), "{}\n").unwrap();
        let ctx = h.ctx();

        for (pkg, path) in [
            ("../escape", "libs/libskia.xcframework"),
            ("demo-binaries", "../escape.xcframework"),
        ] {
            let target: SpmTarget = serde_json::from_str(&format!(
                r#"{{"type":"framework","name":"libskia","package":{pkg:?},"path":{path:?}}}"#
            ))
            .unwrap();
            let mut out = GeneratedTargetSet::default();
            let err = emit_framework_spm_target(&ctx, &pkg_root, &target, &mut out).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidManifest);
        }

        for (pkg, path) in [
            ("missing-binaries", "libs/libskia.xcframework"),
            ("demo-binaries", "libs/missing.xcframework"),
        ] {
            let target: SpmTarget = serde_json::from_str(&format!(
                r#"{{"type":"framework","name":"libskia","package":{pkg:?},"path":{path:?}}}"#
            ))
            .unwrap();
            let mut out = GeneratedTargetSet::default();
            let err = emit_framework_spm_target(&ctx, &pkg_root, &target, &mut out).unwrap_err();
            assert_eq!(err.code(), ErrorCode::ProjectNotFound);
        }
    }

    #[test]
    fn base_native_c_flags_includes_codegen_spec_subdirs_but_not_react_components() {
        let h = PodFallbackHarness::new(&[], &[]);
        let headers_dir = h.app_root.path().join("Headers");
        let codegen_dir = h.app_root.path().join("Sources/ReactCodegen");
        fs::create_dir_all(codegen_dir.join("RNCNetInfoSpec")).unwrap();
        fs::write(
            codegen_dir.join("RNCNetInfoSpec/RNCNetInfoSpec.h"),
            "// spec\n",
        )
        .unwrap();
        fs::create_dir_all(codegen_dir.join("RNCWebViewSpec")).unwrap();
        fs::write(
            codegen_dir.join("RNCWebViewSpec/RNCWebViewSpec.h"),
            "// spec\n",
        )
        .unwrap();
        fs::create_dir_all(codegen_dir.join("EmptyDir")).unwrap();
        fs::create_dir_all(codegen_dir.join("react/renderer/components/RNCSlider")).unwrap();
        fs::write(
            codegen_dir.join("react/renderer/components/RNCSlider/Props.h"),
            "// fabric\n",
        )
        .unwrap();

        let ctx = h.ctx();
        let flags = base_native_c_flags(&ctx, &headers_dir, &codegen_dir);
        let root_flag = format!("-I{}", codegen_dir.display());
        let netinfo_flag = format!("-I{}", codegen_dir.join("RNCNetInfoSpec").display());
        let webview_flag = format!("-I{}", codegen_dir.join("RNCWebViewSpec").display());
        assert!(flags.contains(&root_flag));
        let netinfo_pos = flags.iter().position(|f| f == &netinfo_flag).unwrap();
        let webview_pos = flags.iter().position(|f| f == &webview_flag).unwrap();
        assert!(netinfo_pos < webview_pos);

        for excluded in [
            codegen_dir.join("react"),
            codegen_dir.join("react/renderer/components/RNCSlider"),
            codegen_dir.join("EmptyDir"),
        ] {
            let flag = format!("-I{}", excluded.display());
            assert!(!flags.contains(&flag));
        }
    }

    #[test]
    fn only_release_builds_compile_native_code_without_debug_members() {
        let h = PodFallbackHarness::new(&[], &[]);
        let headers = h.app_root.path().join("Headers");
        let codegen = h.app_root.path().join("Sources/ReactCodegen");
        for configuration in [BuildConfiguration::Debug, BuildConfiguration::Release] {
            let ctx = BuildContext {
                configuration,
                ..h.ctx()
            };
            let release = configuration == BuildConfiguration::Release;
            let swift = base_swift_cc_flags(&ctx, &headers);
            assert_eq!(
                swift.ends_with(&["-Xcc".into(), RELEASE_DEFINE.into()]),
                release
            );
            for flags in [
                base_native_c_flags(&ctx, &headers, &codegen),
                expo_bootstrap_c_flags(&ctx, &headers),
            ] {
                assert_eq!(flags.iter().any(|flag| flag == RELEASE_DEFINE), release);
            }
        }
    }

    #[test]
    fn sibling_package_swift_path_overrides_spm_config_path_for_public_headers() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg_root = h.project_dir.join("packages/unimodules-app-loader");
        fs::create_dir_all(pkg_root.join("ios/UMAppLoader/include/UMAppLoader")).unwrap();
        fs::write(
            pkg_root.join("ios/UMAppLoader/UMAppLoaderProvider.m"),
            "#import <UMAppLoader/UMAppLoaderProvider.h>\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/UMAppLoader/include/UMAppLoader/UMAppLoaderProvider.h"),
            "@interface UMAppLoaderProvider : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("Package.swift"),
            r#"
import PackageDescription
let package = Package(
  name: "unimodules-app-loader",
  targets: [
    .target(name: "UMAppLoader", path: "ios/UMAppLoader", publicHeadersPath: "include")
  ]
)
"#,
        )
        .unwrap();
        let prod: SpmProduct = serde_json::from_str(
            r#"{
                "name": "UMAppLoader",
                "targets": [{ "type": "objc", "name": "UMAppLoader", "path": "ios" }]
            }"#,
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_spm_product_targets_with_options(
            &ctx,
            &pkg_root,
            "1.0.0",
            &prod,
            SpmEmitOptions {
                is_expo_module: true,
                swift_v6: false,
                use_sibling_package_swift: true,
            },
            &mut out,
        )
        .unwrap();

        let app = h.app_root.path();
        assert!(
            app.join("Sources/UMAppLoader/native/UMAppLoaderProvider.m")
                .is_file()
        );
        assert!(
            !app.join("Sources/UMAppLoader/native/UMAppLoader/UMAppLoaderProvider.m")
                .exists()
        );
        assert!(
            app.join("Sources/UMAppLoader/include/UMAppLoader/UMAppLoaderProvider.h")
                .exists()
        );
        assert!(
            app.join("Headers/UMAppLoader/UMAppLoaderProvider.h")
                .exists()
        );
    }

    #[test]
    fn external_spm_config_ignores_third_party_package_swift_layout() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg_root = h.project_dir.join("node_modules/react-native-svg");
        fs::create_dir_all(pkg_root.join("apple")).unwrap();
        fs::write(
            pkg_root.join("apple/RNSVGView.h"),
            "@interface RNSVGView\n@end\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("apple/RNSVGView.mm"),
            "#import \"RNSVGView.h\"\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("Package.swift"),
            r#"
import PackageDescription
let package = Package(
  name: "RNSVG",
  targets: [
    .target(name: "RNSVG", path: ".", sources: ["apple", "common/cpp"], publicHeadersPath: "apple")
  ]
)
"#,
        )
        .unwrap();
        let prod: SpmProduct = serde_json::from_str(
            r#"{
                "name": "RNSVG",
                "targets": [{
                    "type": "objc",
                    "name": "RNSVG",
                    "path": "apple",
                    "pattern": "**/*.mm"
                }]
            }"#,
        )
        .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_spm_product_targets_with_options(
            &ctx,
            &pkg_root,
            "1.0.0",
            &prod,
            SpmEmitOptions {
                is_expo_module: false,
                swift_v6: false,
                use_sibling_package_swift: false,
            },
            &mut out,
        )
        .unwrap();

        let app = h.app_root.path();
        assert!(app.join("Sources/RNSVG/native/RNSVGView.mm").is_file());
        assert!(app.join("Sources/RNSVG/include/RNSVGView.h").exists());
    }

    #[test]
    fn source_expo_core_adds_expo_modules_core_to_expo_fallback_and_quirk_targets_without_self_cycle()
     {
        let mut h = PodFallbackHarness::new(&[], &[]);
        h.core_fw.expo_core = None;
        let ctx = h.ctx();

        let expo_deps = normalize_base_deps(&h.core_fw, true);
        assert!(expo_deps.iter().any(|d| d == "ExpoModulesCore"));

        let rn_deps = normalize_base_deps(&h.core_fw, false);
        assert!(!rn_deps.iter().any(|d| d == "ExpoModulesCore"));
        assert!(rn_deps.iter().any(|d| d == "ReactCodegen"));

        let target: SpmTarget =
            serde_json::from_str(r#"{ "type": "swift", "name": "DemoTarget", "path": "ios" }"#)
                .unwrap();
        let local_names = BTreeSet::new();
        let pkg_map = BTreeMap::new();
        let mut out = GeneratedTargetSet::default();

        let (self_deps, _, _) = resolve_target_dependencies(
            &target,
            None,
            &local_names,
            &pkg_map,
            &ctx,
            Some("ExpoModulesCore"),
            &mut out,
        );
        assert!(!self_deps.iter().any(|d| d == "ExpoModulesCore"));

        let (logbox_deps, _, _) = resolve_target_dependencies(
            &target,
            None,
            &local_names,
            &pkg_map,
            &ctx,
            Some("ExpoLogBox"),
            &mut out,
        );
        assert!(logbox_deps.iter().any(|d| d == "ExpoModulesCore"));
    }

    fn setup_insights_fixture(project_dir: &Path) -> (PathBuf, SpmProduct) {
        let pkg_root = project_dir.join("packages/expo-insights");
        fs::create_dir_all(pkg_root.join("ios/ExpoInsightsObjC/include/ExpoInsights")).unwrap();
        fs::create_dir_all(pkg_root.join("ios/ExpoInsights")).unwrap();
        fs::write(
            pkg_root.join("ios/ExpoInsightsObjC/include/ExpoInsights/EXReactMarker.h"),
            "#import <Foundation/Foundation.h>\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/ExpoInsightsObjC/EXReactMarker.mm"),
            "#import \"ExpoInsights/EXReactMarker.h\"\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("ios/ExpoInsights/InsightsModule.swift"),
            "import ExpoInsightsObjC\npublic struct InsightsModule {}\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("Package.swift"),
            r#"
import PackageDescription
let package = Package(
  name: "expo-insights",
  targets: [
    .target(
      name: "ExpoInsights",
      dependencies: ["ExpoInsightsObjC", .product(name: "ExpoModulesCoreHeaders", package: "ExpoModulesCoreHeaders")],
      path: "ios/ExpoInsights"
    ),
    .target(name: "ExpoInsightsObjC", path: "ios/ExpoInsightsObjC", publicHeadersPath: "include")
  ]
)
"#,
        )
        .unwrap();
        let prod: SpmProduct = serde_json::from_str(
            r#"{"name":"ExpoInsights","targets":[{"type":"cpp","name":"ExpoInsightsObjC"},{"type":"swift","name":"ExpoInsights"}]}"#,
        )
        .unwrap();
        (pkg_root, prod)
    }

    #[test]
    fn sibling_package_swift_local_dependencies_attach_objc_helper_target() {
        let h = PodFallbackHarness::new(&[], &[]);
        let (pkg_root, prod) = setup_insights_fixture(&h.project_dir);
        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_spm_product_targets_with_options(
            &ctx,
            &pkg_root,
            "1.0.0",
            &prod,
            SpmEmitOptions {
                is_expo_module: true,
                swift_v6: false,
                use_sibling_package_swift: true,
            },
            &mut out,
        )
        .unwrap();

        let swift_snippet = out
            .targets
            .iter()
            .find(|t| t.contains(r#"name: "ExpoInsights""#))
            .unwrap();
        assert!(swift_snippet.contains(r#""ExpoInsightsObjC""#));
        assert!(!swift_snippet.contains("ExpoModulesCoreHeaders"));
        let reexports = fs::read_to_string(
            h.app_root
                .path()
                .join("Sources/ExpoInsights/_XdevExports.swift"),
        )
        .unwrap();
        assert_eq!(reexports, "@_exported public import ExpoInsightsObjC\n");
    }

    #[test]
    fn restaging_keeps_an_unchanged_reexports_file_and_removes_a_stale_one() {
        use std::os::unix::fs::MetadataExt as _;
        let h = PodFallbackHarness::new(&[], &[]);
        let (pkg_root, prod) = setup_insights_fixture(&h.project_dir);
        let ctx = h.ctx();
        let stage = |is_expo_module: bool| {
            let mut out = GeneratedTargetSet::default();
            emit_spm_product_targets_with_options(
                &ctx,
                &pkg_root,
                "1.0.0",
                &prod,
                SpmEmitOptions {
                    is_expo_module,
                    swift_v6: false,
                    use_sibling_package_swift: true,
                },
                &mut out,
            )
            .unwrap();
        };
        let sources = h.app_root.path().join("Sources/ExpoInsights");
        let reexports = sources.join("_XdevExports.swift");
        let identity = || {
            let meta = fs::metadata(&reexports).unwrap();
            (meta.ino(), meta.mtime(), meta.mtime_nsec())
        };

        stage(true);
        // An old, exact time: any rewrite moves it, however coarse the clock is.
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::open(&reexports)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let before = identity();
        let leftover = sources.join("Removed.swift");
        fs::write(&leftover, "struct Removed {}\n").unwrap();
        stage(true);
        assert_eq!(identity(), before);
        assert!(!leftover.exists());

        // Changed content is still replaced.
        fs::write(&reexports, "@_exported public import Gone\n").unwrap();
        stage(true);
        assert_eq!(
            fs::read_to_string(&reexports).unwrap(),
            "@_exported public import ExpoInsightsObjC\n"
        );

        // A module that stops being an Expo module gets no re-exports.
        stage(false);
        assert!(!reexports.exists());
    }

    fn setup_sdk59_expo_bootstrap_fixture(project_dir: &Path) -> PathBuf {
        let expo_pkg = project_dir.join("node_modules/expo");
        fs::create_dir_all(expo_pkg.join("ios/Expo")).unwrap();
        fs::create_dir_all(expo_pkg.join("ios/ExpoObjC/include/Expo")).unwrap();
        fs::create_dir_all(expo_pkg.join("ios/ExpoLoader/include/Expo")).unwrap();
        fs::create_dir_all(expo_pkg.join("ios/Tests")).unwrap();

        fs::write(
            expo_pkg.join("ios/Expo/ExpoAppDelegate.swift"),
            "public final class ExpoAppDelegate {}\n",
        )
        .unwrap();
        fs::write(
            expo_pkg.join("ios/ExpoObjC/EXAppDefinesLoader.m"),
            "@import ExpoModulesCore;\n",
        )
        .unwrap();
        fs::write(
            expo_pkg.join("ios/ExpoObjC/include/Expo/Expo.h"),
            "#import <Foundation/Foundation.h>\n",
        )
        .unwrap();
        fs::write(
            expo_pkg.join("ios/ExpoLoader/EXAppDelegatesLoader.m"),
            "#import <Expo/EXAppDelegatesLoader.h>\n@import Expo;\n",
        )
        .unwrap();
        fs::write(
            expo_pkg.join("ios/ExpoLoader/EXDevLoadingView.m"),
            "#import <React/RCTDevLoadingView.h>\n@import Expo;\n",
        )
        .unwrap();
        fs::write(
            expo_pkg.join("ios/ExpoLoader/include/Expo/EXAppDelegatesLoader.h"),
            "@interface EXAppDelegatesLoader : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(
            expo_pkg.join("ios/Tests/ExpoAppDelegateTests.swift"),
            "import XCTest\n",
        )
        .unwrap();
        expo_pkg
    }

    #[test]
    fn prepare_expo_bootstrap_routes_expo_loader_and_prunes_stale_objc() {
        let h = PodFallbackHarness::new(&[], &[]);
        let expo_pkg = setup_sdk59_expo_bootstrap_fixture(&h.project_dir);

        h.app_root
            .write_if_changed(
                Path::new("Sources/Expo_ObjC/EXDevLoadingView.m"),
                b"// stale\n",
            )
            .unwrap();

        let ctx = h.ctx();
        let generated = prepare_expo_bootstrap_targets(&ctx, &expo_pkg).unwrap();
        let app = h.app_root.path();

        assert!(
            app.join("Sources/ExpoRegistration/EXAppDelegatesLoader.m")
                .is_file()
        );
        assert!(
            app.join("Sources/ExpoRegistration/EXDevLoadingView.m")
                .is_file()
        );
        assert!(!app.join("Sources/Expo_ObjC/EXDevLoadingView.m").exists());
        assert!(app.join("Sources/Expo_ObjC/EXAppDefinesLoader.m").is_file());
        assert!(
            !app.join("Sources/Expo/Tests/ExpoAppDelegateTests.swift")
                .exists()
        );

        let objc_snippet = generated
            .targets
            .iter()
            .find(|t| t.contains(r#"name: "Expo_ObjC""#))
            .unwrap();
        assert!(objc_snippet.contains("SwiftInterop"));

        let reg_snippet = generated
            .targets
            .iter()
            .find(|t| t.contains(r#"name: "ExpoRegistration""#))
            .unwrap();
        assert!(reg_snippet.contains(r#""Expo""#));
        assert!(reg_snippet.contains(r#""Expo_ObjC""#));
        assert!(reg_snippet.contains(r#""ExpoModulesCore""#));
        assert!(reg_snippet.contains(r#""React""#));
        assert!(reg_snippet.contains("SwiftInterop"));
        assert!(reg_snippet.contains("cxxSettings"));
        assert!(reg_snippet.contains("\"-ObjC\""));
    }

    #[test]
    fn prepare_expo_bootstrap_routes_flat_layout_swift_importers_to_registration() {
        let h = PodFallbackHarness::new(&[], &[]);
        let expo_pkg = h.project_dir.join("node_modules/expo");
        fs::create_dir_all(expo_pkg.join("ios")).unwrap();

        fs::write(expo_pkg.join("ios/EXAppDelegatesLoader.m"), "// loader\n").unwrap();
        fs::write(
            expo_pkg.join("ios/EXCustomBridge.m"),
            "#import \"Expo-Swift.h\"\n",
        )
        .unwrap();
        fs::write(
            expo_pkg.join("ios/EXAppDefinesLoader.m"),
            "#import \"Expo.h\"\n",
        )
        .unwrap();
        fs::write(
            expo_pkg.join("ios/Expo.h"),
            "#import <Foundation/Foundation.h>\n",
        )
        .unwrap();

        let ctx = h.ctx();
        prepare_expo_bootstrap_targets(&ctx, &expo_pkg).unwrap();
        let app = h.app_root.path();

        assert!(
            app.join("Sources/ExpoRegistration/EXAppDelegatesLoader.m")
                .is_file()
        );
        assert!(
            app.join("Sources/ExpoRegistration/EXCustomBridge.m")
                .is_file()
        );
        assert!(!app.join("Sources/Expo_ObjC/EXCustomBridge.m").exists());
        assert!(app.join("Sources/Expo_ObjC/EXAppDefinesLoader.m").is_file());
        assert!(
            !app.join("Sources/ExpoRegistration/EXAppDefinesLoader.m")
                .exists()
        );
    }

    #[test]
    fn write_c_family_modulemap_prefixes_objc_modules_only() {
        let dir = TempDir::new().unwrap();
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("app")).unwrap();

        let objc_inc = app_root.path().join("Sources/ExpoTaskManagerObjC/include");
        let excludes = vec!["ExcludedHeader.h".to_owned()];
        let rels = BTreeSet::from(["ExcludedHeader.h".to_owned(), "Keep.h".to_owned()]);
        write_c_family_modulemap(
            &app_root,
            &objc_inc,
            "ExpoTaskManagerObjC",
            CModuleMapMode::ObjC,
            &excludes,
            &rels,
        )
        .unwrap();

        let prefix = fs::read_to_string(objc_inc.join("_XdevObjCPrefix.h")).unwrap();
        assert!(prefix.contains("#ifdef __OBJC__"));
        assert!(prefix.contains("#import <Foundation/Foundation.h>"));
        assert!(prefix.contains("#import <UIKit/UIKit.h>"));

        let objc_mm = fs::read_to_string(objc_inc.join("module.modulemap")).unwrap();
        let prefix_pos = objc_mm.find("header \"_XdevObjCPrefix.h\"").unwrap();
        let umbrella_pos = objc_mm.find("umbrella \".\"").unwrap();
        assert!(prefix_pos < umbrella_pos);
        assert!(objc_mm.contains("exclude header \"ExcludedHeader.h\""));
        assert!(!objc_mm.contains("requires cplusplus"));

        let c_inc = app_root.path().join("Sources/PlainCLib/include");
        write_c_family_modulemap(
            &app_root,
            &c_inc,
            "PlainCLib",
            CModuleMapMode::PlainC,
            &[],
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(!c_inc.join("_XdevObjCPrefix.h").exists());
        let c_mm = fs::read_to_string(c_inc.join("module.modulemap")).unwrap();
        assert!(!c_mm.contains("_XdevObjCPrefix.h"));
        assert!(!c_mm.contains("requires cplusplus"));

        let cxx_inc = app_root.path().join("Sources/CxxLib/include");
        write_c_family_modulemap(
            &app_root,
            &cxx_inc,
            "CxxLib",
            CModuleMapMode::Cxx,
            &[],
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(!cxx_inc.join("_XdevObjCPrefix.h").exists());
        let cxx_mm = fs::read_to_string(cxx_inc.join("module.modulemap")).unwrap();
        assert!(cxx_mm.contains("requires cplusplus"));
        assert!(!cxx_mm.contains("_XdevObjCPrefix.h"));
    }

    #[test]
    fn write_c_family_modulemap_fingerprints_umbrella_headers_deterministically() {
        let dir = TempDir::new().unwrap();
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("app")).unwrap();
        let inc = app_root.path().join("Sources/EXUpdates_ObjC/include");
        let render = |excl: &[String], rels: &BTreeSet<String>| {
            write_c_family_modulemap(
                &app_root,
                &inc,
                "EXUpdates_ObjC",
                CModuleMapMode::ObjC,
                excl,
                rels,
            )
            .unwrap();
            fs::read_to_string(inc.join("module.modulemap")).unwrap()
        };

        let empty_mm = render(&[], &BTreeSet::new());
        assert!(!empty_mm.contains("// xdev-umbrella-headers:"));

        let two_headers = BTreeSet::from([
            "EXDeferredRCTRootView.h".to_owned(),
            "EXUpdatesBSPatch.h".to_owned(),
        ]);
        let mm_first = render(&[], &two_headers);
        assert!(mm_first.contains("// xdev-umbrella-headers: "));
        assert_ne!(mm_first, empty_mm);
        assert_eq!(render(&[], &two_headers), mm_first);

        let one_header = BTreeSet::from(["EXDeferredRCTRootView.h".to_owned()]);
        let mm_removed = render(&[], &one_header);
        assert!(mm_removed.contains("// xdev-umbrella-headers: "));
        assert_ne!(mm_removed, mm_first);

        let mm_excluded = render(&["EXUpdatesBSPatch.h".to_owned()], &two_headers);
        assert_eq!(mm_excluded.lines().next(), mm_removed.lines().next());
        assert_ne!(mm_excluded, mm_first);
    }

    #[test]
    fn stage_c_family_spm_files_preserves_flat_aliases_across_warm_runs() {
        let dir = TempDir::new().unwrap();
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("app")).unwrap();
        let inc = app_root.path().join("Sources/EXUpdates_ObjC/include");
        let pkg_root = dir.path().join("pkg");
        let root_dir = pkg_root.join("ios/EXUpdatesObjC");
        let nested_hdr = root_dir.join("include/EXUpdates/EXDeferredRCTRootView.h");
        fs::create_dir_all(nested_hdr.parent().unwrap()).unwrap();
        fs::write(
            &nested_hdr,
            "@interface EXDeferredRCTRootView : NSObject @end\n",
        )
        .unwrap();
        let target: SpmTarget = serde_json::from_str(
            r#"{"type":"objc","name":"EXUpdates_ObjC","path":"ios/EXUpdatesObjC"}"#,
        )
        .unwrap();
        let roots = vec![root_dir];
        let files = vec![nested_hdr];
        let src_target = app_root.path().join("Sources/EXUpdates_ObjC");
        let run1 = stage_c_family_spm_files(
            &app_root,
            &pkg_root,
            &roots,
            &target,
            None,
            &files,
            &src_target,
            &inc,
        )
        .unwrap();
        let run2 = stage_c_family_spm_files(
            &app_root,
            &pkg_root,
            &roots,
            &target,
            None,
            &files,
            &src_target,
            &inc,
        )
        .unwrap();
        assert_eq!(run1.modulemap_rels, run2.modulemap_rels);
        assert!(run1.modulemap_rels.contains("EXDeferredRCTRootView.h"));
        assert!(
            run1.modulemap_rels
                .contains("include/EXUpdates/EXDeferredRCTRootView.h")
        );
    }

    #[test]
    fn write_expo_swift_objc_reexports_skips_cxx_and_non_objc_companions() {
        let dir = TempDir::new().unwrap();
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("app")).unwrap();

        let cxx_objc_mm = app_root.path().join("Sources/CxxHelperObjC/include");
        write_c_family_modulemap(
            &app_root,
            &cxx_objc_mm,
            "CxxHelperObjC",
            CModuleMapMode::Cxx,
            &[],
            &BTreeSet::new(),
        )
        .unwrap();
        let non_objc_mm = app_root.path().join("Sources/PlainHelper/include");
        write_c_family_modulemap(
            &app_root,
            &non_objc_mm,
            "PlainHelper",
            CModuleMapMode::ObjC,
            &[],
            &BTreeSet::new(),
        )
        .unwrap();

        let swift_target: SpmTarget =
            serde_json::from_str(r#"{"type":"swift","name":"DemoSwift"}"#).unwrap();
        let cxx_target: SpmTarget =
            serde_json::from_str(r#"{"type":"cpp","name":"CxxHelperObjC"}"#).unwrap();
        let plain_target: SpmTarget =
            serde_json::from_str(r#"{"type":"objc","name":"PlainHelper"}"#).unwrap();
        let active = vec![&swift_target, &cxx_target, &plain_target];
        let local_names = BTreeSet::from(["DemoSwift", "CxxHelperObjC", "PlainHelper"]);
        let mut out = GeneratedTargetSet::default();
        out.swift_target_deps.insert(
            "DemoSwift".to_owned(),
            vec!["CxxHelperObjC".to_owned(), "PlainHelper".to_owned()],
        );

        let stale = app_root.path().join("Sources/DemoSwift/_XdevExports.swift");
        app_root.write_if_changed(&stale, b"stale").unwrap();
        write_expo_swift_objc_reexports(&app_root, &active, &local_names, &out).unwrap();
        assert!(
            !app_root
                .path()
                .join("Sources/DemoSwift/_XdevExports.swift")
                .exists()
        );
    }

    #[test]
    fn extract_xcconfig_swift_flags_preserves_repeated_xcc_pairs() {
        let mut spec = PodSpec::default();
        spec.pod_target_xcconfig.insert(
            "OTHER_SWIFT_FLAGS".to_owned(),
            "$(inherited) -Xcc -DHAVE_USLEEP=1 -Xcc -DSQLITE_ENABLE_SESSION=1".to_owned(),
        );
        let flags = extract_xcconfig_swift_flags(&spec, BuildConfiguration::Debug);
        assert_eq!(
            flags,
            vec![
                "-Xcc",
                "-DHAVE_USLEEP=1",
                "-Xcc",
                "-DSQLITE_ENABLE_SESSION=1",
            ]
        );
    }

    #[test]
    fn extract_xcconfig_c_and_cxx_flags_handle_other_cflags_and_skip_variables() {
        let mut spec = PodSpec::default();
        spec.pod_target_xcconfig.insert(
            "GCC_PREPROCESSOR_DEFINITIONS".to_owned(),
            "$(inherited) FOO=1".to_owned(),
        );
        spec.pod_target_xcconfig.insert(
            "OTHER_CFLAGS".to_owned(),
            "$(inherited) -DSQLITE_ENABLE_SESSION=1 -DSQLITE_ENABLE_PREUPDATE_HOOK=1 -include \"$(UNEXPANDED)\" -include /abs/ok.h".to_owned(),
        );
        spec.pod_target_xcconfig.insert(
            "OTHER_CFLAGS[config=*Debug*]".to_owned(),
            "-DDEBUG_ONLY=1".to_owned(),
        );
        spec.pod_target_xcconfig.insert(
            "OTHER_CFLAGS[config=*Release*]".to_owned(),
            "-DRELEASE_ONLY=1".to_owned(),
        );
        spec.pod_target_xcconfig.insert(
            "OTHER_CPLUSPLUSFLAGS".to_owned(),
            "$(inherited) -fexceptions".to_owned(),
        );

        let dbg_c = extract_xcconfig_c_flags(&spec, BuildConfiguration::Debug);
        assert_eq!(
            dbg_c,
            vec![
                "-DFOO=1",
                "-DSQLITE_ENABLE_SESSION=1",
                "-DSQLITE_ENABLE_PREUPDATE_HOOK=1",
                "-include",
                "/abs/ok.h",
                "-DDEBUG_ONLY=1",
            ]
        );

        let rel_c = extract_xcconfig_c_flags(&spec, BuildConfiguration::Release);
        assert!(rel_c.contains(&"-DRELEASE_ONLY=1".to_owned()));
        assert!(!rel_c.contains(&"-DDEBUG_ONLY=1".to_owned()));

        assert_eq!(
            extract_xcconfig_cxx_flags(&spec, BuildConfiguration::Debug),
            vec!["-fexceptions"]
        );
    }

    fn setup_expo_sqlite_prune_fixture(project_dir: &Path) -> (PathBuf, PathBuf) {
        let pkg = project_dir.join("node_modules/expo-sqlite");
        let ios = pkg.join("ios");
        fs::create_dir_all(ios.join("ExpoSQLite")).unwrap();
        fs::create_dir_all(ios.join("ExpoSQLiteTests")).unwrap();
        fs::create_dir_all(ios.join("ExpoSQLiteBenchmarks")).unwrap();
        fs::create_dir_all(ios.join("ExpoSQLiteC/include")).unwrap();
        fs::write(pkg.join("package.json"), r#"{"name":"expo-sqlite"}"#).unwrap();
        fs::write(
            ios.join("ExpoSQLite.podspec"),
            "\nPod::Spec.new do |s|\n  s.name = 'ExpoSQLite'\n  s.version = '58.0.14'\n  s.dependency 'ExpoModulesCore'\n  s.source_files = '**/*.{c,h,m,swift}'\n  s.exclude_files = ['ExpoSQLiteTests', 'ExpoSQLiteBenchmarks', 'ExpoSQLiteC']\nend\n",
        )
        .unwrap();
        fs::write(
            ios.join("ExpoSQLite/SQLiteModule.swift"),
            "public class SQLiteModule {}\n",
        )
        .unwrap();
        fs::write(
            ios.join("ExpoSQLiteTests/SQLiteTests.swift"),
            "import ExpoModulesTestCore\n",
        )
        .unwrap();
        fs::write(
            ios.join("ExpoSQLiteBenchmarks/Benchmarks.swift"),
            "import ExpoModulesTestCore\n",
        )
        .unwrap();
        fs::write(
            ios.join("ExpoSQLiteC/ExpoSQLiteC.c"),
            "#include <ExpoSQLiteConfig/ExpoSQLiteConfig.h>\n",
        )
        .unwrap();
        fs::write(
            ios.join("ExpoSQLiteC/include/ExpoSQLiteC.h"),
            "#include <ExpoSQLiteConfig/ExpoSQLiteConfig.h>\n",
        )
        .unwrap();
        fs::write(
            ios.join("sqlite3.c"),
            "int xdev_sqlite3(void) { return 0; }\n",
        )
        .unwrap();
        fs::write(ios.join("sqlite3.h"), "int xdev_sqlite3(void);\n").unwrap();
        (pkg, ios)
    }

    #[test]
    fn emit_podspec_targets_prunes_stale_excluded_sources_and_header_symlinks() {
        let h = PodFallbackHarness::new(&["expo-sqlite"], &["ExpoSQLite"]);
        let (pkg, ios) = setup_expo_sqlite_prune_fixture(&h.project_dir);

        let app = h.app_root.path();
        h.app_root
            .write_if_changed(
                Path::new("Sources/ExpoSQLite/ExpoSQLiteBenchmarks/Benchmarks.swift"),
                b"// stale\n",
            )
            .unwrap();
        h.app_root
            .write_if_changed(
                Path::new("Sources/ExpoSQLite/_XdevResources/PrivacyInfo.xcprivacy"),
                b"<plist/>\n",
            )
            .unwrap();
        h.app_root
            .write_if_changed(
                Path::new("Sources/ExpoSQLite_ObjC/native/ExpoSQLiteC/ExpoSQLiteC.c"),
                b"// stale\n",
            )
            .unwrap();
        #[cfg(unix)]
        h.app_root
            .link_readonly(
                &ios.join("ExpoSQLiteC/include/ExpoSQLiteC.h"),
                Path::new("Sources/ExpoSQLite_ObjC/include/ExpoSQLiteC.h"),
            )
            .unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(&ctx, &pkg, &ios.join("ExpoSQLite.podspec"), true, &mut out)
            .unwrap();

        assert!(
            app.join("Sources/ExpoSQLite/ExpoSQLite/SQLiteModule.swift")
                .is_file()
        );
        assert!(
            app.join("Sources/ExpoSQLite/_XdevResources/PrivacyInfo.xcprivacy")
                .is_file()
        );
        assert!(
            !app.join("Sources/ExpoSQLite/ExpoSQLiteBenchmarks/Benchmarks.swift")
                .exists()
        );
        assert!(
            !app.join("Sources/ExpoSQLite/ExpoSQLiteTests/SQLiteTests.swift")
                .exists()
        );
        assert!(
            app.join("Sources/ExpoSQLite_ObjC/native/sqlite3.c")
                .is_file()
        );
        assert!(
            app.join("Sources/ExpoSQLite_ObjC/include/sqlite3.h")
                .exists()
        );
        assert!(
            !app.join("Sources/ExpoSQLite_ObjC/native/ExpoSQLiteC/ExpoSQLiteC.c")
                .exists()
        );
        assert!(
            fs::symlink_metadata(app.join("Sources/ExpoSQLite_ObjC/include/ExpoSQLiteC.h"))
                .is_err()
        );
    }

    #[test]
    fn prepare_expo_bootstrap_links_source_expo_core_modulemap_when_no_xcframework() {
        let mut h = PodFallbackHarness::new(&[], &[]);
        let expo_pkg = setup_sdk59_expo_bootstrap_fixture(&h.project_dir);
        fs::write(
            expo_pkg.join("ios/ExpoObjC/include/Expo/EXReactRootViewFactory.h"),
            "@class EXReactDelegate;\n",
        )
        .unwrap();

        h.core_fw.expo_core = None;
        let gen_source = prepare_expo_bootstrap_targets(&h.ctx(), &expo_pkg).unwrap();
        let objc_inc = h.app_root.path().join("Sources/Expo_ObjC/include");
        let prefix = fs::read_to_string(objc_inc.join("_XdevExpoObjCPrefix.h")).unwrap();
        assert!(prefix.contains("@import ExpoModulesCore;"));
        let mm = fs::read_to_string(objc_inc.join("module.modulemap")).unwrap();
        let prefix_pos = mm.find("header \"_XdevExpoObjCPrefix.h\"").unwrap();
        let factory_pos = mm.find("header \"EXReactRootViewFactory.h\"").unwrap();
        assert!(prefix_pos < factory_pos);
        let expo_snippet = gen_source
            .targets
            .iter()
            .find(|t| t.contains("name: \"Expo\""))
            .unwrap();
        assert!(expo_snippet.contains("GeneratedModuleMaps-iphoneos/ExpoModulesCore.modulemap"));
        assert!(
            gen_source
                .app_swift_flags
                .iter()
                .any(|f| f.contains("GeneratedModuleMaps-iphoneos/ExpoModulesCore.modulemap"))
        );

        h.core_fw.expo_core = Some(h.dir.path().join("ExpoModulesCore.xcframework"));
        let gen_xcfw = prepare_expo_bootstrap_targets(&h.ctx(), &expo_pkg).unwrap();
        assert!(!objc_inc.join("_XdevExpoObjCPrefix.h").exists());
        let mm_xcfw = fs::read_to_string(objc_inc.join("module.modulemap")).unwrap();
        assert!(!mm_xcfw.contains("_XdevExpoObjCPrefix.h"));
        let expo_xcfw = gen_xcfw
            .targets
            .iter()
            .find(|t| t.contains("name: \"Expo\""))
            .unwrap();
        assert!(!expo_xcfw.contains("ExpoModulesCore.modulemap"));
        assert!(
            !gen_xcfw
                .app_swift_flags
                .iter()
                .any(|f| f.contains("ExpoModulesCore.modulemap"))
        );
    }

    fn seed_sentry_xcframework_fixture(
        h: &PodFallbackHarness,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let pkg = h.project_dir.join("node_modules/@sentry/react-native");
        fs::create_dir_all(pkg.join("ios")).unwrap();
        fs::write(pkg.join("ios/RNSentry.m"), "// objc\n").unwrap();

        let cache = h.dir.path().join("sentry-cache/9.28.0");
        let dev_fw = cache.join("Sentry.xcframework/ios-arm64_arm64e/Sentry.framework");
        let sim_fw = cache.join("Sentry.xcframework/ios-arm64_x86_64-simulator/Sentry.framework");
        let mac_fw = cache.join("OtherMac.xcframework/macos-arm64/OtherMac.framework");
        for dir in [&dev_fw, &sim_fw, &mac_fw] {
            fs::create_dir_all(dir).unwrap();
        }
        let (dev_bin, sim_bin) = (dev_fw.join("Sentry"), sim_fw.join("Sentry"));
        let (dev_extra_a, sim_extra_a) = (cache.join("libExtraDev.a"), cache.join("libExtraSim.a"));
        fs::write(&dev_bin, b"arm64").unwrap();
        fs::write(&sim_bin, b"sim").unwrap();
        fs::write(&dev_extra_a, b"extra-arm64").unwrap();
        fs::write(&sim_extra_a, b"extra-sim").unwrap();
        fs::write(cache.join("Sentry.xcframework/Info.plist"), "<plist/>").unwrap();
        fs::write(cache.join("OtherMac.xcframework/Info.plist"), "<plist/>").unwrap();

        let xcfw_root = cache.join("Sentry.xcframework");
        let spec_json = serde_json::json!({
            "name": "RNSentry",
            "version": "8.18.0",
            "source_files": "ios/**/*.{h,m}",
            "pod_target_xcconfig": {
                "FRAMEWORK_SEARCH_PATHS[sdk=iphoneos*]": format!("$(inherited) \"{}\"", xcfw_root.join("ios-arm64_arm64e").display()),
                "FRAMEWORK_SEARCH_PATHS[sdk=iphonesimulator*]": format!("$(inherited) \"{}\"", xcfw_root.join("ios-arm64_x86_64-simulator").display()),
                "FRAMEWORK_SEARCH_PATHS[sdk=macosx*]": format!("$(inherited) \"{}\"", cache.join("OtherMac.xcframework/macos-arm64").display()),
                "OTHER_LDFLAGS[sdk=iphoneos*]": format!("$(inherited) -force_load \"{}\" -force_load \"{}\" -force_load \"/nonexistent/lib\"", dev_bin.display(), dev_extra_a.display()),
                "OTHER_LDFLAGS[sdk=iphonesimulator*]": format!("$(inherited) -force_load \"{}\" -force_load \"{}\"", sim_bin.display(), sim_extra_a.display())
            }
        });
        let podspec = pkg.join("RNSentry.podspec");
        fs::write(&podspec, "// stub\n").unwrap();
        fs::write(
            pkg.join("RNSentry.podspec.json"),
            serde_json::to_vec(&spec_json).unwrap(),
        )
        .unwrap();
        (pkg, podspec, dev_extra_a, sim_extra_a)
    }

    #[test]
    fn podspec_xcconfig_discovers_sdk_matched_xcframeworks_and_force_load_flags() {
        let h = PodFallbackHarness::new(&[], &[]);
        let (pkg, podspec, dev_extra_a, sim_extra_a) = seed_sentry_xcframework_fixture(&h);

        let ctx = h.ctx();
        let mut out_dev = GeneratedTargetSet::default();
        let dev_deps =
            emit_podspec_fallback_targets(&ctx, &pkg, &podspec, false, &mut out_dev).unwrap();
        assert!(out_dev.binary_targets.contains_key("Sentry"));
        assert!(!out_dev.binary_targets.contains_key("OtherMac"));
        assert!(dev_deps.contains(&"Sentry".to_owned()));
        assert!(
            !out_dev
                .app_linker_flags
                .iter()
                .any(|f| f.contains("Sentry.framework"))
        );
        assert_eq!(
            out_dev.app_linker_flags,
            vec![
                "-Xlinker",
                "-force_load",
                "-Xlinker",
                dev_extra_a.to_str().unwrap()
            ]
        );

        let mut sim_ctx = h.ctx();
        sim_ctx.platform_dir_suffix = "iphonesimulator";
        let mut out_sim = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(&sim_ctx, &pkg, &podspec, false, &mut out_sim).unwrap();
        assert!(
            !out_sim
                .app_linker_flags
                .iter()
                .any(|f| f.contains("Sentry.framework"))
        );
        assert_eq!(
            out_sim.app_linker_flags,
            vec![
                "-Xlinker",
                "-force_load",
                "-Xlinker",
                sim_extra_a.to_str().unwrap()
            ]
        );
    }

    #[test]
    fn podfile_properties_extra_pods_overrides_remote_packages_and_rejects_unsafe_urls() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = h.project_dir.join("node_modules/emoji-picker");
        fs::create_dir_all(pkg.join("ios")).unwrap();
        fs::write(pkg.join("ios/Emoji.swift"), "import MCEmojiPicker\n").unwrap();
        let podspec = pkg.join("EmojiPickerModule.podspec");
        fs::write(
            &podspec,
            r#"{"name":"EmojiPickerModule","version":"1.0.0","dependencies":{"MCEmojiPicker":[],"Mantis":[],"UntrustedPod":[]},"source_files":"ios/**/*.swift"}"#,
        )
        .unwrap();
        fs::write(
            pkg.join("EmojiPickerModule.podspec.json"),
            fs::read(&podspec).unwrap(),
        )
        .unwrap();

        let extra_json = serde_json::json!([
            {
                "name": "MCEmojiPicker",
                "git": "https://github.com/custom-fork/MCEmojiPicker.git",
                "branch": "custom-branch"
            },
            {
                "name": "UntrustedPod",
                "git": "http://insecure.example.com/evil.git",
                "branch": "main"
            }
        ])
        .to_string();
        let ios_dir = h.project_dir.join("ios");
        fs::create_dir_all(&ios_dir).unwrap();
        fs::write(
            ios_dir.join("Podfile.properties.json"),
            serde_json::to_vec(&serde_json::json!({ "apple.extraPods": extra_json })).unwrap(),
        )
        .unwrap();

        let mut ctx = h.ctx();
        ctx.project_ios_dir = Some(&ios_dir);
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(&ctx, &pkg, &podspec, true, &mut out).unwrap();
        assert!(
            out.remote_packages
                .contains(".package(url: \"https://github.com/custom-fork/MCEmojiPicker.git\", branch: \"custom-branch\")")
        );
        assert!(out.remote_packages.contains(
            ".package(url: \"https://github.com/guoyingtao/Mantis.git\", from: \"2.20.0\")"
        ));
        assert!(
            !out.remote_packages
                .iter()
                .any(|p| p.contains("evil.git") || p.contains("UntrustedPod"))
        );
        let staged_emoji = fs::read_to_string(
            h.app_root
                .path()
                .join("Sources/EmojiPickerModule/ios/Emoji.swift"),
        )
        .unwrap();
        assert!(staged_emoji.contains("import React\n"));
        assert!(staged_emoji.contains("import ExpoModulesCore\n"));
        let err = out.check_pod_dependencies(&ctx).unwrap_err();
        assert!(
            err.message()
                .contains("EmojiPickerModule requires UntrustedPod")
        );
        assert!(!err.message().contains("MCEmojiPicker"));
        assert!(!err.message().contains("evil.git"));
    }

    #[test]
    fn podspec_swift_bridge_skips_binary_xcframework_modulemap() {
        let h = PodFallbackHarness::new(&[], &[]);
        let (pkg, podspec, _, _) = seed_sentry_xcframework_fixture(&h);
        fs::write(pkg.join("ios/RNSentryInternal.swift"), "import Sentry\n").unwrap();
        fs::write(
            pkg.join("ios/RNSentryDependency.h"),
            "#import <Foundation/Foundation.h>\n@import Sentry;\n@interface RNDep : NSObject\n@end\n",
        )
        .unwrap();
        let json_path = pkg.join("RNSentry.podspec.json");
        let existing = fs::read_to_string(&json_path).unwrap();
        let mut parsed: serde_json::Value = serde_json::from_str(&existing).unwrap();
        parsed["source_files"] = serde_json::json!("ios/**/*.{h,m,swift}");
        fs::write(&json_path, serde_json::to_vec(&parsed).unwrap()).unwrap();

        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        emit_podspec_fallback_targets(&ctx, &pkg, &podspec, false, &mut out).unwrap();
        let swift = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"RNSentrySwift\""))
            .unwrap();
        assert!(swift.contains("RNSentrySwift_Bridge.modulemap"));
        assert!(!swift.contains("GeneratedModuleMaps-iphoneos/Sentry.modulemap"));
    }

    fn seed_keyboard_controller_fixture(pkg: &Path) -> (PathBuf, SpmTarget, Vec<PathBuf>) {
        let ios = pkg.join("ios");
        fs::create_dir_all(&ios).unwrap();
        let entries = [
            ("SPM.swift", "@_exported import KeyboardControllerObjC\n"),
            (
                "Bridging.h",
                "#import <Foundation/Foundation.h>\n@interface Safe : NSObject\n@end\n",
            ),
            (
                "KeyboardControllerSwift.h",
                "#include <swift/objc-prologue.h>\n",
            ),
            (
                "KeyboardControllerSwiftInterop.h",
                "#import \"react_native_keyboard_controller-Swift.h\"\n",
            ),
        ];
        for (name, body) in entries {
            fs::write(ios.join(name), body).unwrap();
        }
        let target: SpmTarget = serde_json::from_value(serde_json::json!({
            "name": "react_native_keyboard_controller",
            "type": "swift",
            "path": "ios",
            "bridgingHeader": "ios/Bridging.h",
            "bridgeModuleName": "KeyboardControllerObjC"
        }))
        .unwrap();
        let files = vec![
            ios.join("SPM.swift"),
            ios.join("KeyboardControllerSwift.h"),
            ios.join("KeyboardControllerSwiftInterop.h"),
        ];
        (ios, target, files)
    }

    #[test]
    fn spm_swift_bridge_uses_custom_module_name_and_skips_swift_prologue() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = h
            .project_dir
            .join("node_modules/react-native-keyboard-controller");
        let (ios, target, files) = seed_keyboard_controller_fixture(&pkg);
        let ctx = h.ctx();
        let headers_dir = ctx.app_root.path().join("Headers");
        let mut out = GeneratedTargetSet::default();
        emit_swift_spm_target(
            &ctx,
            &pkg,
            &[ios],
            &target,
            &files,
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &headers_dir,
            false,
            false,
            &mut out,
        )
        .unwrap();
        let map = fs::read_to_string(
            h.app_root
                .path()
                .join("Bridges/KeyboardControllerObjC.modulemap"),
        )
        .unwrap();
        assert!(map.contains("Bridging.h"));
        assert!(!map.contains("KeyboardControllerSwift.h"));
        assert!(!map.contains("KeyboardControllerSwiftInterop.h"));
        let staged = fs::read_to_string(
            h.app_root
                .path()
                .join("Sources/react_native_keyboard_controller/SPM.swift"),
        )
        .unwrap();
        assert!(staged.contains("import KeyboardControllerObjC"));
    }

    #[test]
    fn spm_swift_target_skips_package_manifests_and_prunes_stale_files() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = h.project_dir.join("node_modules/react-native-pager-view");
        let ios = pkg.join("ios");
        fs::create_dir_all(&ios).unwrap();
        for (name, body) in [
            ("PagerView.swift", "struct PagerView {}\n"),
            ("Package.swift", "import PackageDescription\n"),
            ("Package@swift-6.0.swift", "import PackageDescription\n"),
        ] {
            fs::write(ios.join(name), body).unwrap();
        }
        let target: SpmTarget = serde_json::from_value(serde_json::json!({
            "name": "RNCPagerViewSwift",
            "type": "swift",
            "path": "ios"
        }))
        .unwrap();
        let source_target = h.app_root.path().join("Sources/RNCPagerViewSwift");
        h.app_root
            .write_if_changed(&source_target.join("Package.swift"), b"stale")
            .unwrap();
        let ctx = h.ctx();
        let files = vec![
            ios.join("PagerView.swift"),
            ios.join("Package.swift"),
            ios.join("Package@swift-6.0.swift"),
        ];
        let inputs = SpmBridgeInputs {
            pkg_root: &pkg,
            roots: &[ios],
            target: &target,
            files: &files,
        };
        stage_spm_swift_sources(&ctx, &inputs, &source_target, "import Foundation\n", false)
            .unwrap();
        assert!(source_target.join("PagerView.swift").is_file());
        assert!(!source_target.join("Package.swift").exists());
        assert!(!source_target.join("Package@swift-6.0.swift").exists());
    }

    #[test]
    fn react_import_clause_respects_explicit_access_levels() {
        assert_eq!(
            react_import_clause_for_sources(&["import UIKit\n"]),
            Some("import React")
        );
        assert_eq!(
            react_import_clause_for_sources(&["import React\n"]),
            Some("import React")
        );
        assert_eq!(
            react_import_clause_for_sources(&["internal import React\n", "import Foundation\n"]),
            Some("internal import React")
        );
        assert_eq!(
            react_import_clause_for_sources(&["@preconcurrency internal import React\n"]),
            Some("internal import React")
        );
        assert_eq!(
            react_import_clause_for_sources(&["public import React\n"]),
            Some("public import React")
        );
        assert_eq!(
            react_import_clause_for_sources(&["package import React\n"]),
            Some("package import React")
        );
        assert_eq!(
            react_import_clause_for_sources(&["@_implementationOnly import React\n"]),
            None
        );
        assert_eq!(
            react_import_clause_for_sources(&["private import React\n"]),
            None
        );
        assert_eq!(
            react_import_clause_for_sources(&[
                "// internal import React\nimport React_RCTAppDelegate\n"
            ]),
            Some("import React")
        );
        assert_eq!(
            build_swift_import_header(
                true,
                &["React".to_owned()],
                None,
                Some("internal import React"),
            ),
            "import Foundation\nimport UIKit\ninternal import React\nimport ExpoModulesCore\n"
        );
        assert_eq!(
            build_swift_import_header(true, &[], None, None),
            "import Foundation\nimport UIKit\nimport ExpoModulesCore\n"
        );
        assert_eq!(
            build_spm_swift_import_prefix(
                "ExpoNotifications",
                true,
                &["React".to_owned(), "ExpoModulesCore".to_owned()],
                &[],
                None,
                Some("internal import React"),
            ),
            "import Foundation\nimport UIKit\ninternal import React\nimport ExpoModulesCore\n"
        );
    }

    #[test]
    fn legacy_cxx_library_links_libcxx_once_without_forcing_objc() {
        let legacy_only = render_linker_settings(&[], &["stdc++".to_owned()], false);
        assert!(legacy_only.contains(r#".linkedLibrary("c++")"#));
        let libraries = ["c", "sqlite3", "stdc++", "c++"].map(str::to_owned);
        for objc in [false, true] {
            let flags = render_linker_settings(&[], &libraries, objc);
            assert!(!flags.contains("stdc++"));
            assert_eq!(flags.matches(r#".linkedLibrary("c++")"#).count(), 1);
            assert!(flags.contains(r#".linkedLibrary("sqlite3")"#));
            assert_eq!(flags.contains("-ObjC"), objc);
        }
        assert!(!render_linker_settings(&[], &[], false).contains("c++"));
    }

    #[test]
    fn stripe_mixed_pod_has_distinct_module_names() {
        let spec = PodSpec {
            name: "stripe-react-native".into(),
            header_dir: Some("stripe_react_native".into()),
            source_files: vec!["ios/**/*.{swift,mm}".into()],
            ..Default::default()
        };
        let mut targets =
            plan_targets_from_podspec(&spec, &["ios/Foo.swift".into(), "ios/Foo.mm".into()]);
        apply_podspec_module_name(&spec, &mut targets);
        assert_eq!(
            planned_podspec_public_targets(&spec, &targets),
            ["stripe_react_native", "stripe-react-native_ObjC"]
        );
        assert_eq!(targets[1].internal_dependencies, ["stripe_react_native"]);
        assert_ne!(sanitize_module_ident(&targets[1].name), targets[0].name);
    }

    #[test]
    fn maps_named_products_and_checksum_verified_binaries() {
        let h = PodFallbackHarness::new(&[], &[]);
        let mut ctx = h.ctx();
        let ios = h.project_dir.join("ios");
        fs::create_dir_all(&ios).unwrap();
        ctx.project_ios_dir = Some(&ios);
        let items = serde_json::json!([
            {"name":"billing","git":"https://example.org/openiap.git","product":"OpenIAP","version":"3.6.0"},
            {"name":"video","product":"VideoSDK","url":"https://example.org/sdk.zip","checksum":"a".repeat(64)},
            {"name":"bad","url":"https://example.org/sdk.zip","checksum":"b".repeat(63)},
            {"name":"bad2","url":"http://example.org/sdk.zip","checksum":"b".repeat(64)},
            {"name":"bad3","git":"https://example.org/sdk.git","product":"a\"b"},
            {"name":"bad4","url":"https://example.org/sdk.zip","checksum":"g".repeat(64)}
        ]);
        fs::write(
            ios.join("Podfile.properties.json"),
            serde_json::json!({"apple.extraPods":items.to_string()}).to_string(),
        )
        .unwrap();
        assert_eq!(read_extra_pod_remotes(Some(&ios)).len(), 2);
        let spec = PodSpec {
            name: "Demo".into(),
            dependencies: vec!["billing".into(), "video".into()],
            ..Default::default()
        };
        let mut out = GeneratedTargetSet::default();
        let deps = collect_podspec_remote_deps(&ctx, &ios, &spec, &mut out).unwrap();
        assert_eq!(
            deps.clauses,
            [
                r#".product(name: "OpenIAP", package: "openiap")"#,
                r#".target(name: "VideoSDK")"#
            ]
        );
        let mut second = GeneratedTargetSet::default();
        collect_podspec_remote_deps(&ctx, &ios, &spec, &mut second).unwrap();
        out.merge(second);
        assert_eq!(out.targets.len(), 1);
        assert!(out.targets[0].contains(".binaryTarget(name: \"VideoSDK\""));
        assert_eq!(out.remote_packages.len(), 1);
    }

    #[test]
    fn resolves_both_google_signin_pods_and_their_direct_dependencies() {
        // The Expo adapter declares three additional CocoaPods dependencies
        // even though AppCheckCore also imports these through SwiftPM.
        let h = PodFallbackHarness::new(&[], &[]);
        let ctx = h.ctx();
        let mut out = GeneratedTargetSet::default();
        let mut spec = PodSpec {
            name: "RNGoogleSignin".into(),
            dependencies: vec!["GoogleSignIn".into(), "React-Core".into()],
            ..Default::default()
        };
        spec.dependency_requirements
            .insert("GoogleSignIn".into(), vec!["~> 9.0".into()]);
        let rn = collect_podspec_remote_deps(&ctx, &h.project_dir, &spec, &mut out).unwrap();
        assert_eq!(rn.clauses.len(), 1);
        spec.name = "ExpoAdapterGoogleSignIn".into();
        spec.dependencies.extend([
            "GoogleUtilities/Environment".into(),
            "GoogleUtilities/UserDefaults".into(),
            "RecaptchaInterop".into(),
        ]);
        let expo = collect_podspec_remote_deps(&ctx, &h.project_dir, &spec, &mut out).unwrap();
        out.check_pod_dependencies(&ctx).unwrap();
        assert_eq!(out.remote_packages.len(), 3);
        assert_eq!(expo.clauses[0], rn.clauses[0]);
        assert_eq!(
            expo.clauses
                .iter()
                .filter_map(|c| crate::pod_quirks::extract_spm_product_name(c))
                .collect::<Vec<_>>(),
            [
                "GoogleSignIn",
                "GULEnvironment",
                "GULUserDefaults",
                "RecaptchaInterop"
            ]
        );
    }

    #[test]
    fn reported_pods_work_without_overrides_and_respect_versions() {
        let h = PodFallbackHarness::new(&[], &[]);
        let ctx = h.ctx();
        let mut spec = PodSpec {
            name: "Demo".into(),
            dependencies: ["openiap", "GoogleSignIn", "SuperwallKit", "RTKWebRTC"]
                .map(str::to_owned)
                .to_vec(),
            ..Default::default()
        };
        spec.dependency_requirements
            .insert("openiap".into(), vec!["3.6.1".into()]);
        spec.dependency_requirements
            .insert("RTKWebRTC".into(), vec!["137.7151.10.2".into()]);
        let mut out = GeneratedTargetSet::default();
        let deps = collect_podspec_remote_deps(&ctx, &h.project_dir, &spec, &mut out).unwrap();
        out.check_pod_dependencies(&ctx).unwrap();
        assert_eq!(deps.clauses.len(), 4);
        assert!(deps.clauses[0].contains("OpenIAP"));
        assert!(
            out.remote_packages
                .iter()
                .any(|p| p.contains("exact: \"3.6.1\""))
        );
        assert!(out.targets[0].contains("RTKWebRTC-137.7151.10.2.zip"));
        spec.dependency_requirements.clear();
        let mut other = GeneratedTargetSet::default();
        collect_podspec_remote_deps(&ctx, &h.project_dir, &spec, &mut other).unwrap();
        assert!(other.check_pod_dependencies(&ctx).is_err());
    }

    #[test]
    fn reports_only_active_missing_pods_once_with_versions() {
        let h = PodFallbackHarness::new(&[], &["Local"]);
        let ctx = h.ctx();
        let spec = PodSpec {
            name: "Demo".into(),
            dependencies: vec!["Demo/Main".into(), "Unknown".into(), "Local/Part".into()],
            default_subspecs: vec!["Main".into()],
            subspecs: vec![
                PodSpec {
                    name: "Main".into(),
                    dependencies: vec!["Unknown".into(), "Codec/Video".into()],
                    dependency_requirements: BTreeMap::from([(
                        "Codec/Video".into(),
                        vec![">= 3".into(), "< 4".into()],
                    )]),
                    ..Default::default()
                },
                PodSpec {
                    name: "Disabled".into(),
                    dependencies: vec!["Inactive".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut out = GeneratedTargetSet::default();
        collect_podspec_remote_deps(&ctx, &h.project_dir, &spec, &mut out).unwrap();
        let err = out.check_pod_dependencies(&ctx).unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnresolvedNativeDependency);
        assert_eq!(
            err.message(),
            "Unresolved iOS dependencies:\n  Demo requires Codec/Video (>= 3, < 4)\n  Demo requires Unknown"
        );
    }

    #[test]
    fn checks_the_whole_graph_before_reporting_a_missing_provider() {
        let h = PodFallbackHarness::new(&[], &[]);
        let ctx = h.ctx();
        let spec = PodSpec {
            name: "Demo".into(),
            dependencies: [
                "React-Core",
                "ReactCommon/turbomodule/core",
                "RCT-Folly",
                "Yoga",
                "hermes-engine",
                "ExpoModulesCore",
                "Binary",
                "Source",
                "Explicit",
                "RNWorklets",
            ]
            .map(str::to_owned)
            .to_vec(),
            spm_dependencies: vec![make_test_spm_dep(
                "https://example.org/SDK.git",
                "exactVersion",
                Some(("version", "1.0.0")),
                &["Explicit"],
            )],
            ..Default::default()
        };
        let mut part = GeneratedTargetSet::default();
        collect_podspec_remote_deps(&ctx, &h.project_dir, &spec, &mut part).unwrap();
        let mut graph = GeneratedTargetSet::default();
        graph.merge(part);
        let err = graph.check_pod_dependencies(&ctx).unwrap_err();
        assert!(err.message().contains("requires Binary"));
        assert!(err.message().contains("requires Source"));
        graph
            .binary_targets
            .insert("Binary".into(), h.project_dir.join("Binary.xcframework"));
        graph
            .targets
            .push(r#".target(name: "Source", dependencies: [])"#.into());
        graph.check_pod_dependencies(&ctx).unwrap();
    }

    #[test]
    fn missing_spm_products_are_reported_unless_explicitly_disabled() {
        let h = PodFallbackHarness::new(&[], &[]);
        let ctx = h.ctx();
        let (_, product) = sample_opt_autolink_product(&h.project_dir);
        let target = &product.targets[0];
        let mut graph = GeneratedTargetSet::default();
        let disabled = BTreeMap::from([("OptProduct".to_owned(), None)]);
        append_remote_product_clauses(target, &disabled, &ctx, &mut graph, &mut Vec::new());
        graph.check_pod_dependencies(&ctx).unwrap();
        append_remote_product_clauses(target, &BTreeMap::new(), &ctx, &mut graph, &mut Vec::new());
        let err = graph.check_pod_dependencies(&ctx).unwrap_err();
        assert!(err.message().contains("DemoMod requires OptProduct"));
    }

    #[test]
    fn webrtc_pod_links_jitsi_product_with_the_requested_milestone() {
        let h = PodFallbackHarness::new(&[], &[]);
        let ctx = h.ctx();
        let pod = "JitsiWebRTC";
        for (requirement, remote_version) in [
            ("~> 155.0.0", None),
            ("155.0.1", None),
            ("155.0.0", Some(r#"exact: "155.0.0""#)),
            ("~> 137.0.0", Some(r#".upToNextMinor(from: "137.0.0")"#)),
        ] {
            let spec = PodSpec {
                name: "react-native-webrtc".to_owned(),
                dependencies: vec!["React-Core".to_owned(), pod.to_owned()],
                dependency_requirements: BTreeMap::from([(
                    pod.to_owned(),
                    vec![requirement.to_owned()],
                )]),
                ..Default::default()
            };
            let mut out = GeneratedTargetSet::default();
            let deps = collect_podspec_remote_deps(&ctx, &h.project_dir, &spec, &mut out).unwrap();
            out.check_pod_dependencies(&ctx).unwrap();
            let Some(version) = remote_version else {
                assert_eq!(deps.clauses, [r#".target(name: "WebRTC")"#]);
                assert!(out.remote_packages.is_empty());
                assert!(out.targets[0].contains("v155.0.1/WebRTC.xcframework.zip"));
                assert!(out.targets[0].contains("checksum:"));
                continue;
            };
            assert_eq!(out.targets, Vec::<String>::new());
            assert_eq!(
                deps.clauses,
                [r#".product(name: "WebRTC", package: "webrtc")"#]
            );
            assert_eq!(
                out.remote_packages,
                BTreeSet::from([format!(
                    r#".package(url: "https://github.com/jitsi/webrtc.git", {version})"#
                )])
            );
        }
    }

    #[test]
    fn collect_podspec_remote_deps_respects_bitdrift_version_requirements() {
        let h = PodFallbackHarness::new(&[], &[]);
        let spec_base = h.project_dir.as_path();
        let ctx = h.ctx();

        for version in ["0.17.26", "0.53.0"] {
            let mut dep_reqs = BTreeMap::new();
            dep_reqs.insert("BitdriftCapture".to_owned(), vec![version.to_owned()]);
            let podspec = PodSpec {
                name: "BdReactNative".to_owned(),
                dependencies: vec!["BitdriftCapture".to_owned()],
                dependency_requirements: dep_reqs,
                ..Default::default()
            };
            let mut out = GeneratedTargetSet::default();
            let remote_deps =
                collect_podspec_remote_deps(&ctx, spec_base, &podspec, &mut out).unwrap();
            assert!(!remote_deps.has_quoted_shims);
            assert_eq!(remote_deps.prefix_headers, Vec::<PathBuf>::new());
            assert_eq!(
                remote_deps.clauses,
                vec![".product(name: \"Capture\", package: \"capture-ios\")"]
            );
            assert!(out.remote_packages.contains(&format!(
                ".package(url: \"https://github.com/bitdriftlabs/capture-ios.git\", exact: {version:?})"
            )));
        }
    }

    #[test]
    fn excluded_subspec_header_does_not_leak_into_the_include_search_path() {
        let h = PodFallbackHarness::new(&[], &[]);
        let spec = PodSpec {
            name: "Picker".to_owned(),
            subspecs: vec![PodSpec {
                name: "Gallery".to_owned(),
                exclude_files: vec!["ios/Gallery/Gallery.h".to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let base = h.project_dir.join("picker");
        let target = h.project_dir.join("out/Sources/Picker");
        let mut dirs = BTreeSet::from([base.join("ios/Gallery"), base.join("ios/src")]);
        filter_excluded_header_dirs(&spec, &base, &target, &mut dirs);
        assert_eq!(
            dirs,
            BTreeSet::from([target.join("native/ios/Gallery"), base.join("ios/src")])
        );
    }

    #[test]
    fn crop_picker_can_import_the_namespaced_cocoapods_header() {
        let h = PodFallbackHarness::new(&[], &[]);
        let ctx = h.ctx();
        let spec = PodSpec {
            name: "RNImageCropPicker".to_owned(),
            dependencies: vec!["TOCropViewController".to_owned()],
            ..Default::default()
        };
        let mut out = GeneratedTargetSet::default();
        let deps = collect_podspec_remote_deps(&ctx, &h.project_dir, &spec, &mut out).unwrap();
        assert!(!deps.has_quoted_shims);
        let header = ctx
            .app_root
            .path()
            .join("Headers/TOCropViewController/TOCropViewController.h");
        assert_eq!(
            fs::read_to_string(header).unwrap(),
            "#import <TOCropViewController.h>\n"
        );
    }

    #[test]
    fn ssziparchive_podspec_stages_iquote_compat_shim_and_remote_dep() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg_ios = h.project_dir.join("node_modules/rn-zip/ios");
        fs::create_dir_all(&pkg_ios).unwrap();
        fs::write(
            pkg_ios.join("RNZipArchive.h"),
            "#import \"SSZipArchive/SSZipArchive.h\"\n",
        )
        .unwrap();
        fs::write(
            pkg_ios.join("RNZipArchive.mm"),
            "#import \"RNZipArchive.h\"\n",
        )
        .unwrap();
        let spec_base = h.project_dir.join("node_modules/rn-zip");
        let mut dep_reqs = BTreeMap::new();
        dep_reqs.insert("SSZipArchive".to_owned(), vec!["~>2.5.5".to_owned()]);
        let podspec = PodSpec {
            name: "RNZipArchive".to_owned(),
            dependencies: vec!["SSZipArchive".to_owned()],
            dependency_requirements: dep_reqs,
            ..Default::default()
        };
        let planned = vec![DerivedPodTarget {
            name: "RNZipArchive".to_owned(),
            kind: DerivedTargetKind::ObjcCxx,
            sources: vec!["ios/RNZipArchive.mm".to_owned()],
            headers: vec!["ios/RNZipArchive.h".to_owned()],
            internal_dependencies: Vec::new(),
            isolated_compiler_flags: Vec::new(),
        }];
        let ctx = h.ctx();
        let headers_dir = ctx.app_root.path().join("Headers/RNZipArchive");
        let emit = PodspecEmitContext {
            spec_base: &spec_base,
            spec: &podspec,
            headers_dir: &headers_dir,
            shared_dirs: &[],
            xcconfig_flags: &[],
            vendored_deps: &[],
            pod_resource_files: &[],
            is_expo_module: false,
        };
        let mut out = GeneratedTargetSet::default();
        emit_standard_podspec_targets(&ctx, &emit, &planned, &mut out).unwrap();

        assert!(out.remote_packages.contains(
            r#".package(url: "https://github.com/ZipArchive/ZipArchive.git", .upToNextMinor(from: "2.5.5"))"#
        ));
        let rendered = out.targets.join("\n");
        assert!(rendered.contains(r#".product(name: "ZipArchive", package: "ZipArchive")"#));
        let shim_root = ctx.app_root.path().join("Headers/QuotedCompat");
        let shim_header = shim_root.join("SSZipArchive/SSZipArchive.h");
        assert_eq!(
            fs::read_to_string(&shim_header).unwrap(),
            "#import <ZipArchive.h>\n"
        );
        let iquote_pair = format!(r#""-iquote","{}""#, shim_root.display());
        let inc_pair = format!(r#""-I{}""#, shim_root.display());
        assert!(rendered.contains(&iquote_pair), "{rendered}");
        assert!(!rendered.contains(&inc_pair), "{rendered}");
    }

    #[test]
    fn sentry_hybridsdk_podspec_stages_prefix_header_shim_and_remote_dep() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg_ios = h.project_dir.join("node_modules/@sentry/react-native/ios");
        fs::create_dir_all(&pkg_ios).unwrap();
        fs::write(pkg_ios.join("SentrySDKWrapper.h"), "").unwrap();
        fs::write(pkg_ios.join("SentrySDKWrapper.m"), "@import Sentry;\n").unwrap();
        let spec_base = h.project_dir.join("node_modules/@sentry/react-native");
        let mut dep_reqs = BTreeMap::new();
        dep_reqs.insert("Sentry/HybridSDK".to_owned(), vec!["8.58.0".to_owned()]);
        let podspec = PodSpec {
            name: "RNSentry".to_owned(),
            dependencies: vec!["Sentry/HybridSDK".to_owned()],
            dependency_requirements: dep_reqs,
            ..Default::default()
        };
        let planned = vec![DerivedPodTarget {
            name: "RNSentry".to_owned(),
            kind: DerivedTargetKind::ObjcCxx,
            sources: vec!["ios/SentrySDKWrapper.m".to_owned()],
            headers: vec!["ios/SentrySDKWrapper.h".to_owned()],
            internal_dependencies: Vec::new(),
            isolated_compiler_flags: Vec::new(),
        }];
        let ctx = h.ctx();
        let headers_dir = ctx.app_root.path().join("Headers/RNSentry");
        let emit = PodspecEmitContext {
            spec_base: &spec_base,
            spec: &podspec,
            headers_dir: &headers_dir,
            shared_dirs: &[],
            xcconfig_flags: &[],
            vendored_deps: &[],
            pod_resource_files: &[],
            is_expo_module: false,
        };
        let mut out = GeneratedTargetSet::default();
        emit_standard_podspec_targets(&ctx, &emit, &planned, &mut out).unwrap();

        assert!(out.remote_packages.contains(
            r#".package(url: "https://github.com/getsentry/sentry-cocoa.git", exact: "8.58.0")"#
        ));
        let rendered = out.targets.join("\n");
        assert!(rendered.contains(r#".product(name: "Sentry", package: "sentry-cocoa")"#));
        let shim_header = ctx
            .app_root
            .path()
            .join("Headers/QuotedCompat/SentryHybridPrefix.h");
        assert_eq!(
            fs::read_to_string(&shim_header).unwrap(),
            "#if defined(__OBJC__) && __has_feature(modules)\n@import Sentry._Hybrid;\n#endif\n"
        );
        let include_pair = format!(r#""-include","{}""#, shim_header.display());
        assert!(rendered.contains(&include_pair), "{rendered}");
    }

    #[test]
    fn core_framework_paths_reports_hermes_target_name_for_v0_and_v1() {
        let make = |hermes: &str| CoreFrameworkPaths {
            react: PathBuf::from("/tmp/React.xcframework"),
            react_dependencies: PathBuf::from("/tmp/ReactNativeDependencies.xcframework"),
            hermes: PathBuf::from(hermes),
            expo_jsi: None,
            expo_core: None,
            expo_worklets: None,
        };
        assert_eq!(
            make("/tmp/destroot/Library/Frameworks/universal/hermes.xcframework")
                .hermes_target_name(),
            "hermes"
        );
        assert_eq!(
            make("/tmp/destroot/Library/Frameworks/universal/hermesvm.xcframework")
                .hermes_target_name(),
            "hermesvm"
        );
    }

    #[test]
    fn prepare_codegen_targets_supports_flat_rn81_layout() {
        let h = PodFallbackHarness::new(&[], &[]);
        for (rel, body) in [
            ("RCTAppDependencyProvider.h", "// dep h\n"),
            ("RCTAppDependencyProvider.mm", "// dep mm\n"),
            ("ReactAppDependencyProvider.podspec", "# podspec\n"),
            ("RCTModuleProviders.h", "// mod h\n"),
            ("RCTModuleProviders.mm", "// mod mm\n"),
            ("ReactCodegen.podspec", "# podspec\n"),
            ("DemoSpec/Spec.h", "// spec h\n"),
        ] {
            let path = h.codegen_ios_dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let ctx = h.ctx();
        let out = prepare_codegen_targets(&ctx).unwrap();
        let dep_dir = h.app_root.path().join("Sources/ReactAppDependencyProvider");
        let codegen_dir = h.app_root.path().join("Sources/ReactCodegen");
        assert!(dep_dir.join("RCTAppDependencyProvider.h").is_file());
        assert!(dep_dir.join("RCTAppDependencyProvider.mm").is_file());
        assert!(!codegen_dir.join("RCTAppDependencyProvider.h").exists());
        assert!(!codegen_dir.join("RCTAppDependencyProvider.mm").exists());
        assert!(codegen_dir.join("RCTModuleProviders.h").is_file());
        assert!(codegen_dir.join("DemoSpec/Spec.h").is_file());
        assert!(codegen_dir.join("module.modulemap").is_file());
        assert!(
            h.app_root
                .path()
                .join("Headers/ReactAppDependencyProvider/RCTAppDependencyProvider.h")
                .is_file()
        );
        assert!(
            h.app_root
                .path()
                .join("Headers/ReactCodegen/RCTModuleProviders.h")
                .is_file()
        );
        assert_eq!(out.app_dependencies, vec!["ReactAppDependencyProvider"]);
    }

    fn write_expo_modules_core_fixture(project_dir: &Path) -> (PathBuf, PathBuf) {
        let core_pkg = project_dir.join("node_modules/expo-modules-core");
        let expo_pkg = project_dir.join("node_modules/expo");
        fs::create_dir_all(core_pkg.join("ios")).unwrap();
        fs::create_dir_all(expo_pkg.join("ios")).unwrap();
        fs::write(
            core_pkg.join("package.json"),
            r#"{"name":"expo-modules-core","version":"3.0.20"}"#,
        )
        .unwrap();
        fs::write(
            core_pkg.join("ExpoModulesCore.podspec"),
            "Pod::Spec.new do |s|\n  s.name = 'ExpoModulesCore'\n  s.version = '3.0.20'\n  s.source_files = 'ios/**/*.{h,m,mm,swift}'\nend\n",
        )
        .unwrap();
        fs::write(
            core_pkg.join("ios/AppContext.swift"),
            "@objc(EXAppContext)\npublic class AppContext {}\n",
        )
        .unwrap();
        fs::write(
            core_pkg.join("ios/EXEventEmitter.h"),
            "// Swift compatibility headers (e.g. `ExpoModulesCore-Swift.h`) are unavailable.\n@class EXAppContext;\n@interface EXEventEmitter : NSObject\n@end\n",
        )
        .unwrap();
        fs::write(
            core_pkg.join("ios/Bridge.mm"),
            "#import <ExpoModulesCore/Swift.h>\n",
        )
        .unwrap();
        fs::write(expo_pkg.join("ios/Expo.swift"), "public struct Expo {}\n").unwrap();
        (core_pkg, expo_pkg)
    }

    fn assert_expo_core_fallback_output(app_root: &Path, merged: &GeneratedTargetSet) {
        let swift_idx = merged
            .targets
            .iter()
            .position(|t| t.starts_with(".target(name: \"ExpoModulesCore\","))
            .unwrap();
        let objc_idx = merged
            .targets
            .iter()
            .position(|t| t.starts_with(".target(name: \"ExpoModulesCore_ObjC\","))
            .unwrap();
        assert!(swift_idx < objc_idx);
        assert!(merged.targets[swift_idx].contains("-import-underlying-module"));
        assert!(!merged.targets[swift_idx].contains("dependencies: [\"ExpoModulesCore\""));
        assert!(merged.targets[objc_idx].contains("\"ExpoModulesCore\""));
        assert!(
            merged
                .app_dependencies
                .contains(&"ExpoModulesCore".to_owned())
        );
        assert!(
            merged
                .app_dependencies
                .contains(&"ExpoModulesCore_ObjC".to_owned())
        );
        let staged_swift =
            fs::read_to_string(app_root.join("Sources/ExpoModulesCore/ios/AppContext.swift"))
                .unwrap();
        assert!(!staged_swift.contains("import ExpoModulesCore"));
        let bridge_map =
            fs::read_to_string(app_root.join("Bridges/ExpoModulesCore.modulemap")).unwrap();
        assert!(bridge_map.contains("EXEventEmitter.h"), "{bridge_map}");
        let objc_map = fs::read_to_string(
            app_root.join("Sources/ExpoModulesCore_ObjC/include/module.modulemap"),
        )
        .unwrap();
        assert!(
            objc_map.contains("module ExpoModulesCore_ObjC"),
            "{objc_map}"
        );
        assert!(!objc_map.contains("umbrella"), "{objc_map}");
        let expo_snippet = merged
            .targets
            .iter()
            .find(|t| t.starts_with(".target(name: \"Expo\","))
            .unwrap();
        assert!(expo_snippet.contains("Bridges/ExpoModulesCore.modulemap"));
        assert!(!expo_snippet.contains("GeneratedModuleMaps-iphoneos/ExpoModulesCore.modulemap"));
        assert!(
            merged
                .app_swift_flags
                .iter()
                .any(|f| f.contains("Bridges/ExpoModulesCore.modulemap"))
        );
        assert!(
            !merged
                .app_swift_flags
                .iter()
                .any(|f| f.contains("GeneratedModuleMaps-iphoneos/ExpoModulesCore.modulemap"))
        );
    }

    #[test]
    fn expo_modules_core_podspec_fallback_emits_swift_then_objc_and_dedups_modulemap() {
        let mut h = PodFallbackHarness::new(&[], &[]);
        h.core_fw.expo_core = None;
        let (core_pkg, expo_pkg) = write_expo_modules_core_fixture(&h.project_dir);
        let manifest = ExpoAutolinkingManifest {
            modules: vec![ExpoModuleEntry {
                package_name: "expo-modules-core".to_owned(),
                package_version: "3.0.20".to_owned(),
                pods: vec![xdev_core::autolinking::ExpoPodEntry {
                    pod_name: "ExpoModulesCore".to_owned(),
                    podspec_dir: core_pkg,
                }],
                swift_module_names: Vec::new(),
                debug_only: false,
                modules: Vec::new(),
                app_delegate_subscribers: Vec::new(),
                react_delegate_handlers: Vec::new(),
            }],
        };
        let ctx = h.ctx();
        let mut merged = prepare_expo_bootstrap_targets(&ctx, &expo_pkg).unwrap();
        let core_out = prepare_expo_module_targets(&ctx, &manifest).unwrap();
        merged.targets.extend(core_out.targets);
        merged.app_dependencies.extend(core_out.app_dependencies);
        merged.swift_target_deps.extend(core_out.swift_target_deps);
        merged
            .swift_bridge_flags
            .extend(core_out.swift_bridge_flags);
        propagate_swift_bridge_flags(&mut merged);
        assert_expo_core_fallback_output(h.app_root.path(), &merged);
    }

    #[test]
    fn collect_shared_pod_header_dirs_includes_fabric_components_parent() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = h.project_dir.join("node_modules/react-native-screens");
        let comp_parent = pkg.join("common/cpp/react/renderer/components");
        let comp_leaf = comp_parent.join("rnscreens");
        fs::create_dir_all(&comp_leaf).unwrap();
        fs::write(comp_leaf.join("Foo.h"), "// header\n").unwrap();

        let dirs = collect_shared_pod_header_dirs(&pkg).unwrap();
        assert!(dirs.contains(&pkg.join("common/cpp")));
        assert!(dirs.contains(&comp_parent));
        assert!(dirs.contains(&comp_leaf));

        let codegen_dir = h.app_root.path().join("Sources/ReactCodegen");
        let codegen_components = codegen_dir.join("react/renderer/components");
        fs::create_dir_all(&codegen_components).unwrap();
        let headers_dir = h.app_root.path().join("Headers");
        let flags = base_native_c_flags(&h.ctx(), &headers_dir, &codegen_dir);
        assert!(flags.contains(&format!("-I{}", codegen_components.display())));
    }

    #[test]
    fn adapts_objcxx_constexpr_objc_literals_without_mutating_source() {
        assert_eq!(
            adapt_objcxx_constexpr_objc_literals(
                "static constexpr int X = 42;\n// static constexpr auto Y = @1;\n"
            ),
            None
        );
        let dir = TempDir::new().unwrap();
        let mm_dir = dir.path().join("ios");
        fs::create_dir_all(&mm_dir).unwrap();
        let src = mm_dir.join("Header.mm");
        let original = "static constexpr auto DEFAULT_TITLE_FONT_SIZE = @17;\nstatic constexpr auto DEFAULT_TITLE_LARGE_FONT_SIZE = @34;\n";
        fs::write(&src, original).unwrap();
        let mut header_dirs = BTreeSet::new();
        let staged =
            String::from_utf8(render_staged_c_source(&src, &mut header_dirs).unwrap()).unwrap();
        assert_eq!(
            staged,
            "static const auto DEFAULT_TITLE_FONT_SIZE = @17;\nstatic const auto DEFAULT_TITLE_LARGE_FONT_SIZE = @34;\n"
        );
        assert!(header_dirs.contains(&mm_dir));
        assert_eq!(fs::read_to_string(&src).unwrap(), original);

        let normal = mm_dir.join("Normal.mm");
        fs::write(&normal, "int ok = 1;\n").unwrap();
        let mut normal_dirs = BTreeSet::new();
        let normal_staged =
            String::from_utf8(render_staged_c_source(&normal, &mut normal_dirs).unwrap()).unwrap();
        assert!(normal_staged.starts_with("#include "));
        assert!(normal_dirs.is_empty());
    }

    #[test]
    fn collect_shared_pod_header_dirs_includes_capitalized_common_cpp() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = h.project_dir.join("node_modules/react-native-worklets");
        let leaf = pkg.join("Common/cpp/worklets/Registries");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("WorkletRuntimeRegistry.h"), "#pragma once\n").unwrap();
        let apple_dir = pkg.join("apple/worklets/apple");
        fs::create_dir_all(&apple_dir).unwrap();
        fs::write(apple_dir.join("WorkletsModule.h"), "#pragma once\n").unwrap();

        let dirs = collect_shared_pod_header_dirs(&pkg).unwrap();
        assert!(dirs.contains(&pkg.join("Common/cpp")));
        assert!(dirs.contains(&leaf));
        assert!(!dirs.contains(&pkg.join("apple")));
        assert!(!dirs.contains(&apple_dir));
    }

    #[test]
    fn extract_xcconfig_c_flags_handles_config_scoped_preprocessor_definitions() {
        let mut xcconfig = BTreeMap::new();
        xcconfig.insert(
            "GCC_PREPROCESSOR_DEFINITIONS".to_owned(),
            "$(inherited) BASE_FLAG=1".to_owned(),
        );
        xcconfig.insert(
            "GCC_PREPROCESSOR_DEFINITIONS[config=*Debug*]".to_owned(),
            "$(inherited) HERMES_ENABLE_DEBUGGER=1 BASE_FLAG=1".to_owned(),
        );
        xcconfig.insert(
            "GCC_PREPROCESSOR_DEFINITIONS[config=*Release*]".to_owned(),
            "$(inherited) RELEASE_ONLY=1".to_owned(),
        );
        let spec = PodSpec {
            name: "RNWorklets".to_owned(),
            pod_target_xcconfig: xcconfig,
            ..Default::default()
        };

        let dbg = extract_xcconfig_c_flags(&spec, BuildConfiguration::Debug);
        assert_eq!(dbg, vec!["-DBASE_FLAG=1", "-DHERMES_ENABLE_DEBUGGER=1"]);
        let rel = extract_xcconfig_c_flags(&spec, BuildConfiguration::Release);
        assert_eq!(rel, vec!["-DBASE_FLAG=1", "-DRELEASE_ONLY=1"]);
    }

    #[test]
    fn podspec_nested_subspec_stages_header_mappings_dir_without_modulemap() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = h.project_dir.join("node_modules/react-native-worklets");
        let cpp_dir = pkg.join("Common/cpp/worklets/Registries");
        let apple_dir = pkg.join("apple/worklets/apple");
        fs::create_dir_all(&cpp_dir).unwrap();
        fs::create_dir_all(&apple_dir).unwrap();
        fs::write(cpp_dir.join("WorkletRuntimeRegistry.h"), "#pragma once\n").unwrap();
        fs::write(
            cpp_dir.join("WorkletRuntimeRegistry.cpp"),
            "#include <worklets/Registries/WorkletRuntimeRegistry.h>\n",
        )
        .unwrap();
        fs::write(apple_dir.join("WorkletsModule.h"), "#pragma once\n").unwrap();
        fs::write(
            apple_dir.join("WorkletsModule.mm"),
            "#import <worklets/apple/WorkletsModule.h>\n",
        )
        .unwrap();
        let podspec = pkg.join("RNWorklets.podspec.json");
        fs::write(
            &podspec,
            r#"{
  "name": "RNWorklets",
  "version": "0.5.1",
  "subspecs": [
    {
      "name": "worklets",
      "source_files": "Common/cpp/worklets/**/*.{cpp,h}",
      "header_dir": "worklets",
      "header_mappings_dir": "Common/cpp/worklets",
      "subspecs": [
        {
          "name": "apple",
          "source_files": "apple/worklets/**/*.{mm,h,m}",
          "header_dir": "worklets",
          "header_mappings_dir": "apple/worklets"
        }
      ]
    }
  ]
}"#,
        )
        .unwrap();

        let mut out = GeneratedTargetSet::default();
        let added =
            emit_podspec_fallback_targets(&h.ctx(), &pkg, &podspec, false, &mut out).unwrap();
        assert_eq!(added, vec!["RNWorklets"]);

        let headers = h.app_root.path().join("Headers");
        assert!(
            headers
                .join("worklets/Registries/WorkletRuntimeRegistry.h")
                .is_file()
        );
        assert!(headers.join("worklets/apple/WorkletsModule.h").is_file());
        assert!(!headers.join("worklets/module.modulemap").exists());
        assert!(
            h.app_root
                .path()
                .join("Sources/RNWorklets/native/Common/cpp/worklets/Registries/WorkletRuntimeRegistry.cpp")
                .is_file()
        );
        assert!(
            h.app_root
                .path()
                .join("Sources/RNWorklets/native/apple/worklets/apple/WorkletsModule.mm")
                .is_file()
        );
    }

    #[test]
    fn expo_bootstrap_routes_expo_swift_h_importers_to_registration() {
        assert!(is_expo_registration_objc_source(
            Path::new("AppDelegates/EXAppDelegateWrapper.mm"),
            "EXAppDelegateWrapper.mm",
            b"#import <Expo/EXAppDelegateWrapper.h>\n#import <Expo/Swift.h>\n",
        ));
        assert!(is_expo_registration_objc_source(
            Path::new("AppDelegates/EXReactRootViewFactory.mm"),
            "EXReactRootViewFactory.mm",
            b"#import <Expo/EXReactRootViewFactory.h>\n#import \"Swift.h\"\n",
        ));
        assert!(!is_expo_registration_objc_source(
            Path::new("EXAppDefinesLoader.m"),
            "EXAppDefinesLoader.m",
            b"#import <Expo/EXAppDefinesLoader.h>\n",
        ));
        assert!(!is_expo_registration_objc_source(
            Path::new("AppDelegates/EXLegacyAppDelegateWrapper.m"),
            "EXLegacyAppDelegateWrapper.m",
            b"#import <Expo/EXLegacyAppDelegateWrapper.h>\n",
        ));
    }

    #[test]
    fn synthesized_vfs_allows_non_modular_includes_in_framework_modules() {
        const FLAG: &str = "-Wno-non-modular-include-in-framework-module";
        let h = PodFallbackHarness::new(&[], &[]);
        let headers_dir = h.app_root.path().join("Headers");
        let codegen_dir = h.app_root.path().join("Sources/ReactCodegen");

        let mut synth_bridge = h.header_bridge.clone();
        synth_bridge.layout = ReactHeaderLayout::SynthesizedVfs;
        let mut synth_ctx = h.ctx();
        synth_ctx.header_bridge = &synth_bridge;
        assert!(
            base_native_c_flags(&synth_ctx, &headers_dir, &codegen_dir)
                .iter()
                .any(|f| f == FLAG)
        );
        assert!(
            expo_bootstrap_c_flags(&synth_ctx, &headers_dir)
                .iter()
                .any(|f| f == FLAG)
        );
        assert!(
            base_swift_cc_flags(&synth_ctx, &headers_dir)
                .windows(2)
                .any(|w| w == ["-Xcc", FLAG])
        );

        let mut legacy_bridge = h.header_bridge.clone();
        legacy_bridge.layout = ReactHeaderLayout::LegacyVfsTemplate;
        let mut legacy_ctx = h.ctx();
        legacy_ctx.header_bridge = &legacy_bridge;
        assert!(
            !base_native_c_flags(&legacy_ctx, &headers_dir, &codegen_dir)
                .iter()
                .any(|f| f == FLAG)
        );
        assert!(
            !expo_bootstrap_c_flags(&legacy_ctx, &headers_dir)
                .iter()
                .any(|f| f == FLAG)
        );
        assert!(
            !base_swift_cc_flags(&legacy_ctx, &headers_dir)
                .iter()
                .any(|f| f == FLAG)
        );
    }

    #[test]
    fn podspec_project_header_files_stay_out_of_public_include_and_modulemap() {
        let h = PodFallbackHarness::new(&[], &[]);
        let pkg = h.project_dir.join("node_modules/react-native-screens");
        let ios_dir = pkg.join("ios");
        let bridging_dir = ios_dir.join("bridging");
        let cpp_dir = pkg.join("common/cpp");
        fs::create_dir_all(&bridging_dir).unwrap();
        fs::create_dir_all(&cpp_dir).unwrap();
        fs::write(ios_dir.join("Public.h"), "#pragma once\n").unwrap();
        fs::write(ios_dir.join("Public.mm"), "#import \"Public.h\"\n").unwrap();
        fs::write(bridging_dir.join("Swift-Bridging.h"), "#pragma once\n").unwrap();
        fs::write(
            cpp_dir.join("FrameCorrectionModes.h"),
            "#include <cstdint>\n",
        )
        .unwrap();
        let podspec = pkg.join("RNScreens.podspec.json");
        fs::write(
            &podspec,
            r#"{
  "name": "RNScreens",
  "version": "4.16.0",
  "source_files": "ios/**/*.{h,mm}",
  "project_header_files": "ios/bridging/Swift-Bridging.h",
  "subspecs": [
    {
      "name": "common",
      "source_files": "common/cpp/**/*.{cpp,h}",
      "project_header_files": "common/cpp/**/*.h",
      "header_dir": "rnscreens"
    }
  ]
}"#,
        )
        .unwrap();

        let mut out = GeneratedTargetSet::default();
        let added =
            emit_podspec_fallback_targets(&h.ctx(), &pkg, &podspec, false, &mut out).unwrap();
        assert_eq!(added, vec!["RNScreens"]);

        let inc = h.app_root.path().join("Sources/RNScreens/include");
        assert!(inc.join("Public.h").is_file());
        assert!(!inc.join("Swift-Bridging.h").exists());
        assert!(!inc.join("FrameCorrectionModes.h").exists());
        assert!(!inc.join("common/cpp/FrameCorrectionModes.h").exists());
        assert!(
            h.app_root
                .path()
                .join("Sources/RNScreens/native/common/cpp/FrameCorrectionModes.h")
                .is_file()
        );
        assert!(
            h.app_root
                .path()
                .join("Headers/rnscreens/FrameCorrectionModes.h")
                .is_file()
        );
    }

    #[test]
    fn expo_bootstrap_respects_expo_podspec_swift_language_mode() {
        let h = PodFallbackHarness::new(&[], &[]);
        let expo_pkg = h.project_dir.join("node_modules/expo");
        fs::create_dir_all(expo_pkg.join("ios")).unwrap();
        fs::write(expo_pkg.join("ios/Expo.swift"), "public struct Expo {}\n").unwrap();

        let absent = prepare_expo_bootstrap_targets(&h.ctx(), &expo_pkg).unwrap();
        let absent_target = absent
            .targets
            .iter()
            .find(|t| t.contains("name: \"Expo\""))
            .unwrap();
        assert!(absent_target.contains(".swiftLanguageMode(.v5)"));

        fs::write(
            expo_pkg.join("Expo.podspec"),
            "Pod::Spec.new do |s|\n  s.swift_version = '5.9'\nend\n",
        )
        .unwrap();
        let v5 = prepare_expo_bootstrap_targets(&h.ctx(), &expo_pkg).unwrap();
        let v5_target = v5
            .targets
            .iter()
            .find(|t| t.contains("name: \"Expo\""))
            .unwrap();
        assert!(v5_target.contains(".swiftLanguageMode(.v5)"));

        fs::write(
            expo_pkg.join("Expo.podspec"),
            "Pod::Spec.new do |s|\n  s.swift_version = '6.0'\nend\n",
        )
        .unwrap();
        let v6 = prepare_expo_bootstrap_targets(&h.ctx(), &expo_pkg).unwrap();
        let v6_target = v6
            .targets
            .iter()
            .find(|t| t.contains("name: \"Expo\""))
            .unwrap();
        assert!(v6_target.contains(".swiftLanguageMode(.v6)"));
    }

    fn emit_bridge_header_fixture(
        h: &PodFallbackHarness,
        pkg_name: &str,
        target_name: &str,
        header_name: &str,
        header_body: &str,
    ) -> (PathBuf, String) {
        let pkg_dir = h.project_dir.join("node_modules").join(pkg_name);
        fs::create_dir_all(pkg_dir.join("ios")).unwrap();
        let rel = format!("ios/{header_name}");
        fs::write(pkg_dir.join(&rel), header_body).unwrap();
        let spec = PodSpec {
            name: pkg_name.to_owned(),
            header_dir: Some(target_name.to_owned()),
            ..Default::default()
        };
        let target = DerivedPodTarget {
            name: target_name.to_owned(),
            kind: DerivedTargetKind::Swift,
            sources: vec![],
            headers: vec![rel],
            internal_dependencies: vec![],
            isolated_compiler_flags: vec![],
        };
        let mut flags = Vec::new();
        write_swift_bridge_if_needed(
            &h.ctx(),
            &pkg_dir,
            &spec,
            &target,
            &["React".to_owned()],
            &BTreeMap::new(),
            &mut flags,
        )
        .unwrap();
        let bridge = format!("{target_name}_Bridge");
        let prelude = h
            .app_root
            .path()
            .join("Bridges")
            .join(format!("{bridge}-ReactImports.h"));
        let map = fs::read_to_string(
            h.app_root
                .path()
                .join("Bridges")
                .join(format!("{bridge}.modulemap")),
        )
        .unwrap();
        (prelude, map)
    }

    #[test]
    fn swift_bridge_modulemap_prepends_react_prelude_only_on_vfs_layouts() {
        for (layout, expect_prelude) in [
            (ReactHeaderLayout::SynthesizedVfs, true),
            (ReactHeaderLayout::LegacyVfsTemplate, true),
            (ReactHeaderLayout::ReactNativeHeadersXcframework, false),
        ] {
            let mut h = PodFallbackHarness::new(&["demo-menu", "demo-launcher"], &[]);
            h.header_bridge.layout = layout;
            let (menu_prelude, menu_map) = emit_bridge_header_fixture(
                &h,
                "demo-menu",
                "DemoMenu",
                "Bridge.h",
                "#import <React/RCTBridge.h>\n@interface DemoMenuBridge : NSObject\n@end\n",
            );
            assert_eq!(menu_prelude.is_file(), expect_prelude, "layout={layout:?}");
            if expect_prelude {
                let text = fs::read_to_string(&menu_prelude).unwrap();
                assert!(text.contains("@import React;"), "{text}");
                assert!(!text.contains("React_RCTAppDelegate"), "{text}");
                assert!(
                    menu_map
                        .lines()
                        .nth(1)
                        .unwrap_or_default()
                        .contains("DemoMenu_Bridge-ReactImports.h")
                );
            }
            let (launcher_prelude, _) = emit_bridge_header_fixture(
                &h,
                "demo-launcher",
                "DemoLauncher",
                "Controller.h",
                "#import <React_RCTAppDelegate/RCTAppDelegate.h>\n@interface C : NSObject\n@end\n",
            );
            assert_eq!(launcher_prelude.is_file(), expect_prelude);
            if expect_prelude {
                let text = fs::read_to_string(&launcher_prelude).unwrap();
                assert!(
                    text.find("@import React;").unwrap()
                        < text.find("@import React_RCTAppDelegate;").unwrap()
                );
            }
        }
        let h_plain = PodFallbackHarness::new(&["plain-pod"], &[]);
        let (plain_prelude, _) = emit_bridge_header_fixture(
            &h_plain,
            "plain-pod",
            "Plain",
            "Plain.h",
            "#import <Foundation/Foundation.h>\n@interface Plain : NSObject\n@end\n",
        );
        assert!(!plain_prelude.exists());
    }

    #[test]
    fn swift_bridge_flags_filter_fabric_c_defines_from_swift_and_app_propagation() {
        let h = PodFallbackHarness::new(&["demo-launcher"], &[]);
        let pkg = h.project_dir.join("node_modules/demo-launcher");
        fs::create_dir_all(pkg.join("ios")).unwrap();
        fs::write(
            pkg.join("ios/Controller.h"),
            "#import <Foundation/Foundation.h>\n@interface DemoController : NSObject\n@end\n",
        )
        .unwrap();
        let mut xcconfig = BTreeMap::new();
        xcconfig.insert(
            "OTHER_CFLAGS[config=*Debug*]".to_owned(),
            "$(inherited) -DEX_DEV_LAUNCHER_VERSION=6.0.13 -DRN_FABRIC_ENABLED -DRCT_NEW_ARCH_ENABLED".to_owned(),
        );
        let spec = PodSpec {
            name: "demo-launcher".to_owned(),
            pod_target_xcconfig: xcconfig,
            ..Default::default()
        };
        let target = DerivedPodTarget {
            name: "DemoLauncher".to_owned(),
            kind: DerivedTargetKind::Swift,
            sources: vec![],
            headers: vec!["ios/Controller.h".to_owned()],
            internal_dependencies: vec![],
            isolated_compiler_flags: vec![],
        };
        let mut swift_flags = Vec::new();
        let emission = write_swift_bridge_if_needed(
            &h.ctx(),
            &pkg,
            &spec,
            &target,
            &["React".to_owned()],
            &BTreeMap::new(),
            &mut swift_flags,
        )
        .unwrap()
        .unwrap();
        let bridge_flags = match emission {
            SwiftBridgeEmission::SeparateModule { flags, .. }
            | SwiftBridgeEmission::UnderlyingModule { flags } => flags,
        };
        let mut merged = GeneratedTargetSet {
            app_dependencies: vec!["DemoLauncher".to_owned()],
            ..GeneratedTargetSet::default()
        };
        merged
            .swift_bridge_flags
            .insert("DemoLauncher".to_owned(), bridge_flags);
        propagate_swift_bridge_flags(&mut merged);

        for flags in [&swift_flags, &merged.app_swift_flags] {
            assert!(
                flags.contains(&"-DEX_DEV_LAUNCHER_VERSION=6.0.13".to_owned()),
                "{flags:?}"
            );
            assert!(
                !flags.iter().any(|f| {
                    f == "-DRCT_NEW_ARCH_ENABLED"
                        || f.starts_with("-DRCT_NEW_ARCH_ENABLED=")
                        || f == "-DRN_FABRIC_ENABLED"
                        || f.starts_with("-DRN_FABRIC_ENABLED=")
                }),
                "{flags:?}"
            );
        }
    }

    fn write_unsafe_subspec_fixture(pkg: &Path) {
        let files = [
            (
                "ios/Launcher.swift",
                "import Foundation\npublic class Launcher {}\n",
            ),
            (
                "ios/EXDevLauncherController.h",
                "#import <Foundation/Foundation.h>\n@interface EXDevLauncherController : NSObject\n@end\n",
            ),
            (
                "ios/EXDevLauncherController.m",
                "#import <EXDevLauncher/EXDevLauncher-Swift.h>\n#import <EXDevLauncher/Interceptor.h>\n@implementation EXDevLauncherController\n@end\n",
            ),
            (
                "ios/Unsafe/Interceptor.h",
                "#import <Foundation/Foundation.h>\n@interface Interceptor : NSObject\n@end\n",
            ),
            (
                "ios/Unsafe/Interceptor.m",
                "#import <EXDevLauncher/Interceptor.h>\n@implementation Interceptor\n@end\n",
            ),
            (
                "expo-dev-launcher.podspec.json",
                r#"{
  "name": "expo-dev-launcher",
  "version": "6.0.13",
  "header_dir": "EXDevLauncher",
  "source_files": "ios/**/*.{h,m,mm,swift}",
  "exclude_files": "ios/Unsafe/**/*.{h,m,mm,swift}",
  "default_subspecs": "Main",
  "subspecs": [
    {
      "name": "Unsafe",
      "source_files": "ios/Unsafe/**/*.{h,m,mm,swift}",
      "compiler_flags": "-x objective-c++ -std=c++20 -fno-objc-arc"
    },
    {
      "name": "Main",
      "dependencies": { "expo-dev-launcher/Unsafe": [] }
    }
  ]
}
"#,
            ),
        ];
        fs::create_dir_all(pkg.join("ios/Unsafe")).unwrap();
        for (rel, body) in files {
            fs::write(pkg.join(rel), body).unwrap();
        }
    }

    #[test]
    fn podspec_fallback_isolates_unsafe_objcxx_no_arc_subspec() {
        let h = PodFallbackHarness::new(&["expo-dev-launcher"], &["expo-dev-launcher"]);
        let pkg = h.project_dir.join("node_modules/expo-dev-launcher");
        write_unsafe_subspec_fixture(&pkg);
        let mut out = GeneratedTargetSet::default();
        let public = emit_podspec_fallback_targets(
            &h.ctx(),
            &pkg,
            &pkg.join("expo-dev-launcher.podspec.json"),
            true,
            &mut out,
        )
        .unwrap();
        assert_eq!(
            public,
            vec![
                "EXDevLauncher",
                "expo-dev-launcher",
                "expo-dev-launcher_Unsafe"
            ]
        );
        let main_objc = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"expo-dev-launcher\""))
            .unwrap();
        assert!(!main_objc.contains("-fno-objc-arc"), "{main_objc}");
        assert!(!main_objc.contains("objective-c++"), "{main_objc}");
        let unsafe_t = out
            .targets
            .iter()
            .find(|t| t.contains("name: \"expo-dev-launcher_Unsafe\""))
            .unwrap();
        assert!(unsafe_t.contains("-fno-objc-arc"), "{unsafe_t}");
        assert!(!unsafe_t.contains("objective-c++"), "{unsafe_t}");
        assert!(unsafe_t.contains("\"EXDevLauncher\""), "{unsafe_t}");
        assert!(unsafe_t.contains("\"expo-dev-launcher\""), "{unsafe_t}");
        let mm_stub = h
            .app_root
            .path()
            .join("Sources/expo-dev-launcher_Unsafe/native/ios/Unsafe/Interceptor.mm");
        assert!(
            fs::read_to_string(&mm_stub)
                .unwrap()
                .contains("ios/Unsafe/Interceptor.m")
        );
        assert!(
            h.app_root
                .path()
                .join("Headers/EXDevLauncher/Interceptor.h")
                .is_file()
        );
    }
}
