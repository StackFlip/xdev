//! Expo and React Native SwiftPM target generation strictly inside [`SafeOutputRoot`] (ADR-002).
//!
//! Consumes Expo `prebuilds/` + `prebuilds/spm-deps/` first, then `spm.config.json` (in-package or
//! `expo-modules-autolinking/external-configs/ios/`), and falls back to the embedded Ruby
//! `Pod::Spec` JSON stub + minimal quirk descriptors for legacy CocoaPods-only libraries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use xdev_core::autolinking::{ExpoAutolinkingManifest, RnAutolinkingManifest};
use xdev_core::error::XdevError;
use xdev_core::glob::matches_glob;
use xdev_core::model::BuildConfiguration;
use xdev_core::overlay::{
    ReactHeaderBridge, SafeOutputRoot, is_swift_importable_objc_header, write_swift_interop_headers,
};
use xdev_core::podspec::{
    DerivedTargetKind, evaluate_podspec_with_ruby, plan_targets_from_podspec,
};
use xdev_core::spm_config::{SpmProduct, SpmTarget, read_spm_config, resolve_compiler_flags};

use crate::artifacts::extract_tar_gz_safely;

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
    /// `hermesvm.xcframework` path.
    pub hermes: PathBuf,
    /// Optional compiled `ExpoModulesJSI.xcframework` path.
    pub expo_jsi: Option<PathBuf>,
    /// Optional prebuilt `ExpoModulesCore.xcframework` path.
    pub expo_core: Option<PathBuf>,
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
    /// Packages skipped or lacking native iOS targets.
    pub pending_packages: Vec<String>,
}

/// Shared paths and flags passed into target generators.
#[derive(Debug, Clone)]
pub struct BuildContext<'a> {
    /// Safe canonical build root for the app SwiftPM package (`.xdev/build/app`).
    pub app_root: &'a SafeOutputRoot,
    /// Shared frameworks extraction root (`.xdev/build/frameworks`).
    pub frameworks_root: &'a Path,
    /// Generated codegen root (`.xdev/build/codegen/build/generated/ios`).
    pub codegen_ios_dir: &'a Path,
    /// Prepared React header bridge (VFS + modulemap + forwarding headers).
    pub header_bridge: &'a ReactHeaderBridge,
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
}

/// Prepares `ReactCodegen` and `ReactAppDependencyProvider` targets inside `ctx.app_root`.
///
/// # Errors
///
/// Returns [`XdevError`] if copying generated sources or writing the modulemap fails.
pub fn prepare_codegen_targets(ctx: &BuildContext<'_>) -> Result<GeneratedTargetSet, XdevError> {
    let headers_dir = ctx.app_root.path().join("Headers");
    let mut out = GeneratedTargetSet::default();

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
    ctx.app_root
        .write_if_changed(&codegen_dir.join("module.modulemap"), modulemap.as_bytes())?;

    let prefix_path = ctx.app_root.path().join("ExpoPrefix.h");
    ctx.app_root.write_if_changed(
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
    for file_path in walk_package_files(&installed_ios)? {
        let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let ext = file_path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("swift") => {
                let rel = file_path.strip_prefix(&installed_ios).unwrap_or(&file_path);
                let raw = fs::read_to_string(&file_path)
                    .map_err(|err| XdevError::io(&file_path, &err))?;
                let prefixed = format!(
                    "import Expo_ObjC\nimport React_RCTAppDelegate\nimport ExpoModulesCore\n{raw}"
                );
                ctx.app_root
                    .write_if_changed(&swift_dir.join(rel), prefixed.as_bytes())?;
            }
            Some("h") => {
                let raw = fs::read(&file_path).map_err(|err| XdevError::io(&file_path, &err))?;
                ctx.app_root
                    .write_if_changed(&objc_inc.join(file_name), &raw)?;
                if file_name != "Swift.h" {
                    objc_headers.push(file_name.to_owned());
                }
            }
            Some("m" | "mm") => {
                let raw = fs::read(&file_path).map_err(|err| XdevError::io(&file_path, &err))?;
                let target_dir = if file_name == "EXAppDelegatesLoader.m" {
                    &reg_dir
                } else {
                    &objc_dir
                };
                ctx.app_root
                    .write_if_changed(&target_dir.join(file_name), &raw)?;
            }
            _ => {}
        }
    }

    ctx.app_root.write_if_changed(
        &swift_dir.join("Exports.swift"),
        b"@_exported import Expo_ObjC\n@_exported import React_RCTAppDelegate\n",
    )?;
    objc_headers.sort();
    let header_lines: Vec<String> = objc_headers
        .iter()
        .map(|h| format!("  header {h:?}"))
        .collect();
    let modulemap = format!(
        "module Expo_ObjC {{\n{}\n  export *\n}}\n",
        header_lines.join("\n")
    );
    ctx.app_root
        .write_if_changed(&objc_inc.join("module.modulemap"), modulemap.as_bytes())?;
    #[cfg(unix)]
    ctx.app_root
        .link_readonly(&objc_inc, &headers_dir.join("Expo"))?;

    Ok(render_expo_bootstrap_snippets(ctx, &headers_dir))
}

fn render_expo_bootstrap_snippets(
    ctx: &BuildContext<'_>,
    headers_dir: &Path,
) -> GeneratedTargetSet {
    let derived = derived_modulemaps_dir(ctx.app_root.path());
    let hermes_inc = hermes_headers_dir(&ctx.core_frameworks.hermes);
    let prefix = ctx.app_root.path().join("ExpoPrefix.h");

    let mut c_flags = vec![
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
    let mut cxx_flags = c_flags.clone();
    cxx_flags.push("-std=c++20".to_owned());

    let mut swift_flags = base_swift_cc_flags(ctx, headers_dir);
    swift_flags.extend(ctx.macro_plugin_flags.iter().cloned());

    let core_deps = core_framework_names(ctx.core_frameworks);
    let mut expo_swift_deps = core_deps.clone();
    expo_swift_deps.push("Expo_ObjC".to_owned());
    expo_swift_deps.push("ReactAppDependencyProvider".to_owned());

    let mut out = GeneratedTargetSet::default();
    out.targets.push(format!(
        ".target(name: \"Expo_ObjC\", dependencies: {}, publicHeadersPath: \"include\", cSettings: [.unsafeFlags({})], cxxSettings: [.unsafeFlags({})], linkerSettings: [.linkedFramework(\"Foundation\"), .linkedLibrary(\"c++\")])",
        json_array(&core_deps),
        json_array(&c_flags),
        json_array(&cxx_flags),
    ));
    out.targets.push(format!(
        ".target(name: \"Expo\", dependencies: {}, swiftSettings: [.unsafeFlags({})])",
        json_array(&expo_swift_deps),
        json_array(&swift_flags),
    ));
    c_flags.shrink_to_fit();
    out.targets.push(format!(
        ".target(name: \"ExpoRegistration\", dependencies: [\"Expo\", \"Expo_ObjC\"], publicHeadersPath: \".\", cSettings: [.unsafeFlags({})], linkerSettings: [.unsafeFlags([\"-Xlinker\", \"-ObjC\"])])",
        json_array(&c_flags),
    ));
    out.app_dependencies.push("Expo".to_owned());
    out.app_dependencies.push("ExpoRegistration".to_owned());
    out
}

/// Prepares all autolinked Expo modules (prebuilt XCFrameworks + `spm-deps` first, then
/// `spm.config.json`, then Ruby `Pod::Spec` fallback).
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

    for module in &manifest.modules {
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

        let prebuilt_archive = pkg_root
            .join("prebuilds")
            .join("output")
            .join(flavor)
            .join("xcframeworks")
            .join(format!("{}.tar.gz", pod.pod_name));
        if prebuilt_archive.is_file() {
            ingest_prebuilt_expo_module(
                ctx,
                &pkg_root,
                &pod.pod_name,
                &module.package_version,
                flavor,
                &prebuilt_archive,
                &mut out,
            )?;
            continue;
        }

        let spm_path = pkg_root.join("spm.config.json");
        if spm_path.is_file() {
            let cfg = read_spm_config(&spm_path)?;
            if let Some(prod) = cfg.products.iter().find(|p| p.name == pod.pod_name) {
                emit_spm_product_targets(
                    ctx,
                    &pkg_root,
                    &module.package_version,
                    prod,
                    true,
                    &mut out,
                )?;
                out.app_dependencies.push(pod.pod_name.clone());
                continue;
            }
        }

        let podspec_path = pod.podspec_dir.join(format!("{}.podspec", pod.pod_name));
        if podspec_path.is_file() {
            emit_podspec_fallback_targets(ctx, &pkg_root, &podspec_path, true, &mut out)?;
            out.app_dependencies.push(pod.pod_name.clone());
        } else {
            out.pending_packages.push(module.package_name.clone());
        }
    }

    Ok(out)
}

/// Prepares all React Native autolinked libraries (`external-configs/ios/<pkg>/spm.config.json`
/// first, falling back to Ruby `Pod::Spec` evaluation).
///
/// # Errors
///
/// Returns [`XdevError`] if reading configs or generating target overlays fails.
pub fn prepare_rn_library_targets(
    ctx: &BuildContext<'_>,
    manifest: &RnAutolinkingManifest,
    autolinking_pkg_root: Option<&Path>,
) -> Result<GeneratedTargetSet, XdevError> {
    let mut out = GeneratedTargetSet::default();
    for (pkg_name, dep) in &manifest.dependencies {
        if pkg_name == "expo" {
            continue;
        }
        let version = read_pkg_version(&dep.root).unwrap_or_else(|| "0.0.0".to_owned());
        let external_spm = autolinking_pkg_root.map(|root| {
            root.join("external-configs")
                .join("ios")
                .join(pkg_name)
                .join("spm.config.json")
        });
        let local_spm = dep.root.join("spm.config.json");

        let chosen_spm = external_spm
            .filter(|p| p.is_file())
            .or_else(|| local_spm.is_file().then_some(local_spm));

        if let Some(spm_path) = chosen_spm {
            let cfg = read_spm_config(&spm_path)?;
            if let Some(prod) = cfg.products.first() {
                emit_spm_product_targets(ctx, &dep.root, &version, prod, false, &mut out)?;
                append_non_codegen_names(&prod.targets, &mut out.app_dependencies);
                continue;
            }
        }

        if let Some(ios) = &dep.platforms.ios
            && ios.podspec_path.is_file()
        {
            emit_podspec_fallback_targets(ctx, &dep.root, &ios.podspec_path, false, &mut out)?;
            let pod_stem = ios
                .podspec_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(pkg_name);
            out.app_dependencies.push(pod_stem.to_owned());
        } else {
            out.pending_packages.push(pkg_name.clone());
        }
    }
    Ok(out)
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

    // Embed transitive prebuilt SwiftPM dependencies (for example expo-image's SDWebImage*).
    let spm_deps_dir = pkg_root.join("prebuilds").join("spm-deps");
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

fn emit_spm_product_targets(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    pkg_version: &str,
    product: &SpmProduct,
    is_expo_module: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let vars = BTreeMap::from([
        ("PACKAGE_VERSION".to_owned(), pkg_version.to_owned()),
        (
            "REACT_NATIVE_MINOR_VERSION".to_owned(),
            ctx.rn_minor.to_owned(),
        ),
    ]);
    let headers_dir = ctx.app_root.path().join("Headers");
    for target in &product.targets {
        if target.name.contains("_codegen_") {
            continue;
        }
        emit_single_spm_target(
            ctx,
            pkg_root,
            target,
            &vars,
            &headers_dir,
            is_expo_module,
            out,
        )?;
    }
    Ok(())
}

fn append_non_codegen_names(targets: &[SpmTarget], dest: &mut Vec<String>) {
    for target in targets {
        if !target.name.contains("_codegen_") {
            dest.push(target.name.clone());
        }
    }
}

fn emit_single_spm_target(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    target: &SpmTarget,
    vars: &BTreeMap<String, String>,
    headers_dir: &Path,
    is_expo_module: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let roots: Vec<PathBuf> = target.paths.as_ref().map_or_else(
        || vec![pkg_root.join(target.path.as_deref().unwrap_or("ios"))],
        |list| list.iter().map(|rel| pkg_root.join(rel)).collect(),
    );
    let mut files = Vec::new();
    for root in &roots {
        if root.is_dir() {
            files.extend(walk_package_files(root)?);
        }
    }
    let deps = normalize_target_deps(&target.dependencies, ctx.core_frameworks, is_expo_module);
    if target.kind == "swift" {
        return emit_swift_spm_target(
            ctx,
            pkg_root,
            target,
            &files,
            &deps,
            headers_dir,
            is_expo_module,
            out,
        );
    }
    let flags = resolve_compiler_flags(
        &target.name,
        target.compiler_flags.as_ref(),
        ctx.configuration,
        vars,
    )?;
    emit_c_family_spm_target(
        ctx,
        pkg_root,
        target,
        &files,
        &deps,
        &flags,
        headers_dir,
        out,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "focused Swift SPM target emitter staying well under 70 lines"
)]
fn emit_swift_spm_target(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    target: &SpmTarget,
    files: &[PathBuf],
    deps: &[String],
    headers_dir: &Path,
    is_expo_module: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = ctx.app_root.path().join("Sources").join(&target.name);
    let prefix = if is_expo_module {
        "import Foundation\nimport UIKit\nimport ExpoModulesCore\n"
    } else {
        "import Foundation\nimport UIKit\nimport React\n"
    };
    for path in files {
        if !has_ext(path, "swift") || is_excluded(pkg_root, path, &target.exclude) {
            continue;
        }
        let rel = path.strip_prefix(pkg_root).unwrap_or(path);
        let raw = fs::read_to_string(path).map_err(|err| XdevError::io(path, &err))?;
        ctx.app_root.write_if_changed(
            &source_target.join(rel),
            format!("{prefix}{raw}").as_bytes(),
        )?;
    }
    let mut swift_flags = base_swift_cc_flags(ctx, headers_dir);
    if is_expo_module {
        swift_flags.extend(ctx.macro_plugin_flags.iter().cloned());
    }
    swift_flags.extend(target.swift_flags.iter().cloned());
    out.targets.push(format!(
        ".target(name: {:?}, dependencies: {}, swiftSettings: [.swiftLanguageMode(.v5), .unsafeFlags({})], linkerSettings: {})",
        target.name,
        json_array(deps),
        json_array(&swift_flags),
        render_linker_settings(&target.linked_frameworks, &target.linked_libraries, false),
    ));
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "focused C/ObjC/C++ SPM target emitter staying well under 70 lines"
)]
fn emit_c_family_spm_target(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    target: &SpmTarget,
    files: &[PathBuf],
    deps: &[String],
    flags: &xdev_core::spm_config::ResolvedCompilerFlags,
    headers_dir: &Path,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = ctx.app_root.path().join("Sources").join(&target.name);
    let include_dir = source_target.join("include");
    for path in files {
        if is_excluded(pkg_root, path, &target.exclude) {
            continue;
        }
        let rel = path.strip_prefix(pkg_root).unwrap_or(path);
        if has_ext(path, "h") || has_ext(path, "hpp") {
            link_header_with_flat_alias(ctx.app_root, path, &source_target, &include_dir, rel)?;
        } else if is_c_family_source(path) {
            let raw = fs::read(path).map_err(|err| XdevError::io(path, &err))?;
            ctx.app_root
                .write_if_changed(&source_target.join("native").join(rel), &raw)?;
        }
    }
    let mod_name = target.name.replace('-', "_");
    let map = if target.kind == "cpp" {
        format!("module {mod_name} {{\n  requires cplusplus\n  umbrella \".\"\n  export *\n}}\n")
    } else {
        format!("module {mod_name} {{\n  umbrella \".\"\n  export *\n}}\n")
    };
    ctx.app_root
        .write_if_changed(&include_dir.join("module.modulemap"), map.as_bytes())?;

    let codegen_dir = ctx.app_root.path().join("Sources").join("ReactCodegen");
    let mut c_flags = base_native_c_flags(ctx, headers_dir, &codegen_dir);
    c_flags.extend(flags.c.iter().cloned());
    let mut cxx_flags = base_native_c_flags(ctx, headers_dir, &codegen_dir);
    cxx_flags.push("-std=c++20".to_owned());
    cxx_flags.extend(flags.cxx.iter().cloned());

    out.targets.push(format!(
        ".target(name: {:?}, dependencies: {}, sources: [\"native\"], publicHeadersPath: \"include\", cSettings: [.unsafeFlags({})], cxxSettings: [.unsafeFlags({})], linkerSettings: {})",
        target.name,
        json_array(deps),
        json_array(&c_flags),
        json_array(&cxx_flags),
        render_linker_settings(&target.linked_frameworks, &target.linked_libraries, true),
    ));
    Ok(())
}

fn link_header_with_flat_alias(
    app_root: &SafeOutputRoot,
    src_path: &Path,
    source_target: &Path,
    include_dir: &Path,
    rel: &Path,
) -> Result<(), XdevError> {
    #[cfg(unix)]
    {
        app_root.link_readonly(src_path, &source_target.join("native").join(rel))?;
        app_root.link_readonly(src_path, &include_dir.join(rel))?;
        if let Some(base) = src_path.file_name() {
            let flat = include_dir.join(base);
            if !flat.exists() {
                app_root.link_readonly(src_path, &flat)?;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (app_root, src_path, source_target, include_dir, rel);
    }
    Ok(())
}

fn emit_podspec_fallback_targets(
    ctx: &BuildContext<'_>,
    pkg_root: &Path,
    podspec_path: &Path,
    is_expo_module: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let spec = evaluate_podspec_with_ruby(podspec_path, ctx.project_ios_dir)?;
    let spec_base = podspec_path.parent().unwrap_or(pkg_root);
    let abs_files = walk_package_files(spec_base)?;
    let rel_files: Vec<String> = abs_files
        .iter()
        .filter_map(|p| p.strip_prefix(spec_base).ok())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();

    let planned = plan_targets_from_podspec(&spec, &rel_files);
    let headers_dir = ctx.app_root.path().join("Headers");
    for derived_target in &planned {
        let mut deps = normalize_target_deps(&[], ctx.core_frameworks, is_expo_module);
        deps.extend(derived_target.internal_dependencies.iter().cloned());
        match derived_target.kind {
            DerivedTargetKind::Swift => {
                emit_podspec_swift_target(
                    ctx,
                    spec_base,
                    &spec,
                    derived_target,
                    &deps,
                    &headers_dir,
                    is_expo_module,
                    out,
                )?;
            }
            DerivedTargetKind::ObjcCxx => {
                write_objc_swift_interop_if_mixed(
                    ctx.app_root,
                    &headers_dir,
                    &spec.name,
                    derived_target,
                )?;
                write_objc_podspec_target(
                    ctx,
                    spec_base,
                    &spec.frameworks,
                    &spec.libraries,
                    &spec.compiler_flags,
                    derived_target,
                    &deps,
                    &headers_dir,
                    out,
                )?;
            }
            DerivedTargetKind::Assembly => {
                emit_podspec_asm_target(ctx.app_root, spec_base, derived_target, out)?;
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "emits Swift target from PodSpec fallback under 70 lines"
)]
fn emit_podspec_swift_target(
    ctx: &BuildContext<'_>,
    spec_base: &Path,
    spec: &xdev_core::podspec::PodSpec,
    target: &xdev_core::podspec::DerivedPodTarget,
    deps: &[String],
    headers_dir: &Path,
    is_expo_module: bool,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = ctx.app_root.path().join("Sources").join(&target.name);
    let mut swift_flags = base_swift_cc_flags(ctx, headers_dir);
    if is_expo_module {
        swift_flags.extend(ctx.macro_plugin_flags.iter().cloned());
    }
    let bridge_name = write_swift_bridge_if_needed(
        ctx.app_root,
        spec_base,
        &target.name,
        &target.headers,
        &mut swift_flags,
    )?;
    let mut imports = vec![
        "import Foundation".to_owned(),
        "import UIKit".to_owned(),
        if is_expo_module {
            "import ExpoModulesCore".to_owned()
        } else {
            "import React".to_owned()
        },
    ];
    if let Some(bridge) = bridge_name {
        imports.push(format!("import {bridge}"));
    }
    let import_header = format!("{}\n", imports.join("\n"));
    for rel in &target.sources {
        let src = spec_base.join(rel);
        let raw = fs::read_to_string(&src).map_err(|err| XdevError::io(&src, &err))?;
        ctx.app_root.write_if_changed(
            &source_target.join(rel),
            format!("{import_header}{raw}").as_bytes(),
        )?;
    }
    out.targets.push(format!(
        ".target(name: {:?}, dependencies: {}, swiftSettings: [.swiftLanguageMode(.v5), .unsafeFlags({})], linkerSettings: {})",
        target.name,
        json_array(deps),
        json_array(&swift_flags),
        render_linker_settings(&spec.frameworks, &spec.libraries, false),
    ));
    Ok(())
}

fn write_objc_swift_interop_if_mixed(
    app_root: &SafeOutputRoot,
    headers_dir: &Path,
    pod_name: &str,
    target: &xdev_core::podspec::DerivedPodTarget,
) -> Result<(), XdevError> {
    if let Some(swift_dep) = target
        .internal_dependencies
        .iter()
        .find(|d| d.ends_with("Swift"))
    {
        let swift_interop = headers_dir.join("SwiftInterop");
        let derived = derived_modulemaps_dir(app_root.path());
        let pod_mod = pod_name.replace('-', "_");
        let aliases = vec![
            format!("{pod_mod}-Swift.h"),
            format!("{pod_mod}/{pod_mod}-Swift.h"),
        ];
        write_swift_interop_headers(
            app_root,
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
    target: &xdev_core::podspec::DerivedPodTarget,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = app_root.path().join("Sources").join(&target.name);
    let inc = source_target.join("include");
    fs::create_dir_all(&inc).map_err(|err| XdevError::io(&inc, &err))?;
    for rel in &target.sources {
        let src = spec_base.join(rel);
        let raw = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
        app_root.write_if_changed(&source_target.join("native").join(rel), &raw)?;
    }
    out.targets.push(format!(
        ".target(name: {:?}, sources: [\"native\"], publicHeadersPath: \"include\")",
        target.name
    ));
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper bundling podspec target pieces cleanly under 70 lines"
)]
fn write_objc_podspec_target(
    ctx: &BuildContext<'_>,
    spec_base: &Path,
    frameworks: &[String],
    libraries: &[String],
    extra_flags: &[String],
    target: &xdev_core::podspec::DerivedPodTarget,
    deps: &[String],
    headers_dir: &Path,
    out: &mut GeneratedTargetSet,
) -> Result<(), XdevError> {
    let source_target = ctx.app_root.path().join("Sources").join(&target.name);
    let include_dir = source_target.join("include");
    for rel in &target.headers {
        let src = spec_base.join(rel);
        #[cfg(unix)]
        {
            ctx.app_root
                .link_readonly(&src, &source_target.join("native").join(rel))?;
            ctx.app_root.link_readonly(&src, &include_dir.join(rel))?;
            if let Some(base) = src.file_name() {
                let flat = include_dir.join(base);
                if !flat.exists() {
                    ctx.app_root.link_readonly(&src, &flat)?;
                }
            }
        }
    }
    for rel in &target.sources {
        let src = spec_base.join(rel);
        let raw = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
        ctx.app_root
            .write_if_changed(&source_target.join("native").join(rel), &raw)?;
    }
    let mod_name = target.name.replace('-', "_");
    ctx.app_root.write_if_changed(
        &include_dir.join("module.modulemap"),
        format!("module {mod_name} {{\n  umbrella \".\"\n  export *\n}}\n").as_bytes(),
    )?;
    let codegen_dir = ctx.app_root.path().join("Sources").join("ReactCodegen");
    let mut c_flags = base_native_c_flags(ctx, headers_dir, &codegen_dir);
    c_flags.extend(extra_flags.iter().cloned());
    let mut cxx_flags = c_flags.clone();
    cxx_flags.push("-std=c++20".to_owned());

    out.targets.push(format!(
        ".target(name: {:?}, dependencies: {}, sources: [\"native\"], publicHeadersPath: \"include\", cSettings: [.unsafeFlags({})], cxxSettings: [.unsafeFlags({})], linkerSettings: {})",
        target.name,
        json_array(deps),
        json_array(&c_flags),
        json_array(&cxx_flags),
        render_linker_settings(frameworks, libraries, true),
    ));
    Ok(())
}

fn write_swift_bridge_if_needed(
    app_root: &SafeOutputRoot,
    spec_base: &Path,
    target_name: &str,
    headers: &[String],
    swift_flags: &mut Vec<String>,
) -> Result<Option<String>, XdevError> {
    let mut importable = Vec::new();
    for rel in headers {
        let abs = spec_base.join(rel);
        if let Ok(text) = fs::read_to_string(&abs)
            && is_swift_importable_objc_header(&text)
        {
            importable.push(abs);
        }
    }
    if importable.is_empty() {
        return Ok(None);
    }
    let bridge = format!("{target_name}_Bridge");
    let map_path = app_root
        .path()
        .join("Bridges")
        .join(format!("{bridge}.modulemap"));
    let mut body = format!("module {bridge} {{\n");
    for header in &importable {
        let quoted = serde_json::to_string(&header.to_string_lossy())
            .unwrap_or_else(|_| format!("\"{}\"", header.display()));
        body.push_str("  header ");
        body.push_str(&quoted);
        body.push('\n');
    }
    body.push_str("  export *\n}\n");
    app_root.write_if_changed(&map_path, body.as_bytes())?;
    swift_flags.push("-Xcc".to_owned());
    swift_flags.push(format!("-fmodule-map-file={}", map_path.display()));
    Ok(Some(bridge))
}

fn base_swift_cc_flags(ctx: &BuildContext<'_>, headers_dir: &Path) -> Vec<String> {
    vec![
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
        format!(
            "-fmodule-map-file={}",
            ctx.header_bridge.app_delegate_modulemap_path.display()
        ),
    ]
}

fn base_native_c_flags(
    ctx: &BuildContext<'_>,
    headers_dir: &Path,
    codegen_dir: &Path,
) -> Vec<String> {
    let hermes_inc = hermes_headers_dir(&ctx.core_frameworks.hermes);
    let derived = derived_modulemaps_dir(ctx.app_root.path());
    vec![
        "-ivfsoverlay".to_owned(),
        ctx.header_bridge
            .vfs_yaml_path
            .to_string_lossy()
            .into_owned(),
        format!("-I{}", ctx.header_bridge.react_headers_dir.display()),
        format!("-I{}", ctx.header_bridge.react_forwarding_dir.display()),
        format!(
            "-I{}",
            ctx.core_frameworks
                .react_dependencies
                .join("Headers")
                .display()
        ),
        format!("-I{}", hermes_inc.display()),
        format!("-I{}", headers_dir.display()),
        format!("-I{}", headers_dir.join("SwiftInterop").display()),
        format!("-I{}", codegen_dir.display()),
        format!("-I{}", derived.display()),
        "-DRCT_NEW_ARCH_ENABLED=1".to_owned(),
        format!("-DREACT_NATIVE_MINOR_VERSION={}", ctx.rn_minor),
        "-DFOLLY_NO_CONFIG=1".to_owned(),
        "-DFOLLY_MOBILE=1".to_owned(),
        "-DFOLLY_USE_LIBCPP=1".to_owned(),
        "-DFOLLY_CFG_NO_COROUTINES=1".to_owned(),
    ]
}

fn core_framework_names(fw: &CoreFrameworkPaths) -> Vec<String> {
    let mut names = vec![
        "React".to_owned(),
        "ReactNativeDependencies".to_owned(),
        "hermesvm".to_owned(),
    ];
    if fw.expo_jsi.is_some() {
        names.push("ExpoModulesJSI".to_owned());
    }
    if fw.expo_core.is_some() {
        names.push("ExpoModulesCore".to_owned());
    }
    names
}

fn normalize_target_deps(
    raw: &[String],
    fw: &CoreFrameworkPaths,
    is_expo_module: bool,
) -> Vec<String> {
    let mut deps: BTreeSet<String> = core_framework_names(fw).into_iter().collect();
    if !is_expo_module {
        deps.insert("ReactCodegen".to_owned());
    }
    for item in raw {
        let mapped = if item == "Hermes" {
            "hermesvm"
        } else if item.contains("_codegen_") {
            "ReactCodegen"
        } else {
            item.rsplit('/').next().unwrap_or(item)
        };
        deps.insert(mapped.to_owned());
    }
    deps.into_iter().collect()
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
    for lib in libraries {
        parts.push(format!(".linkedLibrary({lib:?})"));
    }
    if with_objc {
        parts.push(".linkedLibrary(\"c++\")".to_owned());
        parts.push(".unsafeFlags([\"-Xlinker\", \"-ObjC\"])".to_owned());
    }
    format!("[{}]", parts.join(", "))
}

fn derived_modulemaps_dir(app_dir: &Path) -> PathBuf {
    app_dir
        .join(".build")
        .join("out")
        .join("Intermediates.noindex")
        .join("GeneratedModuleMaps-iphoneos")
}

fn hermes_headers_dir(hermes_xcfw: &Path) -> PathBuf {
    hermes_xcfw
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map_or_else(|| hermes_xcfw.to_path_buf(), |root| root.join("include"))
}

fn locate_package_root(start: &Path) -> Option<PathBuf> {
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

fn walk_package_files(root: &Path) -> Result<Vec<PathBuf>, XdevError> {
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
            } else if ft.is_file() {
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
        safe_root.write_if_changed(&dest_dir.join(rel), &bytes)?;
    }
    Ok(())
}

fn is_excluded(root: &Path, path: &Path, excludes: &[String]) -> bool {
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    excludes.iter().any(|pattern| matches_glob(&rel, pattern))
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
