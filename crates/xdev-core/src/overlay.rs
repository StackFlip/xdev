//! Safe isolated build-root writer, Header Overlays, and SwiftPM manifest generation (ADR-002).
//!
//! Enforces strict canonical containment inside `.xdev/build/` so generated files and header
//! symlinks can never follow a symlink into `node_modules/` or user source files.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{ErrorCode, XdevError};

/// Computes a clean relative path from directory `from_dir` to `to_path` without filesystem calls.
#[must_use]
pub fn relative_path(from_dir: &Path, to_path: &Path) -> PathBuf {
    let from_comps: Vec<Component<'_>> = from_dir.components().collect();
    let to_comps: Vec<Component<'_>> = to_path.components().collect();

    let mut common = 0usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps.get(common) == to_comps.get(common)
    {
        common += 1;
    }

    let mut out = PathBuf::new();
    for comp in from_comps.iter().skip(common) {
        if matches!(comp, Component::Normal(_)) {
            out.push("..");
        }
    }
    for comp in to_comps.iter().skip(common) {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Canonicalized build output directory enforcing strict write and symlink containment.
#[derive(Debug, Clone)]
pub struct SafeOutputRoot {
    canonical_root: PathBuf,
}

impl SafeOutputRoot {
    /// Creates `root` if needed and canonicalizes it as the containment boundary.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if creating or canonicalizing `root` fails.
    pub fn open_or_create(root: &Path) -> Result<Self, XdevError> {
        fs::create_dir_all(root).map_err(|err| XdevError::io(root, &err))?;
        let canonical_root = fs::canonicalize(root).map_err(|err| XdevError::io(root, &err))?;
        Ok(Self { canonical_root })
    }

    /// Creates and opens a child directory `rel`, verifying it stays canonically inside `self`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if `rel` escapes via `..` or an external directory symlink.
    pub fn open_subdir(&self, rel: &Path) -> Result<Self, XdevError> {
        let target = self.assert_contained(rel)?;
        fs::create_dir_all(&target).map_err(|err| XdevError::io(&target, &err))?;
        let canonical = fs::canonicalize(&target).map_err(|err| XdevError::io(&target, &err))?;
        if !canonical.starts_with(&self.canonical_root) {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "refusing subdirectory escaping build root ({}): {} resolves via {}",
                    self.canonical_root.display(),
                    target.display(),
                    canonical.display()
                ),
            ));
        }
        Ok(Self {
            canonical_root: canonical,
        })
    }

    /// Returns the canonical build root path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.canonical_root
    }

    /// Verifies that `target` (and every existing ancestor along its path) stays strictly inside
    /// `self.canonical_root`, rejecting `..` traversal and symlinks pointing outside the root.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if `target` escapes the canonical build root.
    pub fn assert_contained(&self, target: &Path) -> Result<PathBuf, XdevError> {
        let candidate = if target.is_absolute() {
            target.to_path_buf()
        } else {
            self.canonical_root.join(target)
        };

        for comp in candidate.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "refusing parent-traversal path outside build root: {}",
                        target.display()
                    ),
                ));
            }
        }

        // Walk up to the nearest existing ancestor and verify its canonical path stays inside root.
        let mut ancestor = candidate.parent().unwrap_or(&candidate).to_path_buf();
        while !ancestor.exists() {
            let Some(parent) = ancestor.parent() else {
                break;
            };
            ancestor = parent.to_path_buf();
        }
        let real_ancestor =
            fs::canonicalize(&ancestor).map_err(|err| XdevError::io(&ancestor, &err))?;
        if !real_ancestor.starts_with(&self.canonical_root) {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "refusing to write outside build root ({}): {} resolves via {}",
                    self.canonical_root.display(),
                    target.display(),
                    real_ancestor.display()
                ),
            ));
        }

        // Reject symlinked directory targets that point outside the build root.
        if candidate.is_dir() {
            let real_dir =
                fs::canonicalize(&candidate).map_err(|err| XdevError::io(&candidate, &err))?;
            if !real_dir.starts_with(&self.canonical_root) {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "refusing to write into symlinked directory outside build root ({}): {} resolves via {}",
                        self.canonical_root.display(),
                        target.display(),
                        real_dir.display()
                    ),
                ));
            }
        }

        Ok(candidate)
    }

    /// Writes `bytes` to `target` only if changed, guaranteeing `target` never escapes the root.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if containment fails or filesystem I/O fails.
    pub fn write_if_changed(&self, target: &Path, bytes: &[u8]) -> Result<PathBuf, XdevError> {
        let dest = self.assert_contained(target)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
        }
        if let Ok(meta) = fs::symlink_metadata(&dest)
            && meta.file_type().is_symlink()
        {
            fs::remove_file(&dest).map_err(|err| XdevError::io(&dest, &err))?;
        }
        if dest.is_file()
            && let Ok(existing) = fs::read(&dest)
            && existing == bytes
        {
            return Ok(dest);
        }
        fs::write(&dest, bytes).map_err(|err| XdevError::io(&dest, &err))?;
        Ok(dest)
    }

    /// Creates or refreshes a symlink at `target` pointing to `source` (read-only target).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if `target` escapes the build root or symlink creation fails.
    #[cfg(unix)]
    pub fn link_readonly(&self, source: &Path, target: &Path) -> Result<PathBuf, XdevError> {
        use std::os::unix::fs::symlink;

        let dest = self.assert_symlink_slot_contained(target)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
        }
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            if meta.file_type().is_symlink()
                && let Ok(existing) = fs::read_link(&dest)
                && existing == source
            {
                return Ok(dest);
            }
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(&dest).map_err(|err| XdevError::io(&dest, &err))?;
            } else {
                fs::remove_file(&dest).map_err(|err| XdevError::io(&dest, &err))?;
            }
        }
        symlink(source, &dest).map_err(|err| XdevError::io(&dest, &err))?;
        Ok(dest)
    }

    #[cfg(unix)]
    fn assert_symlink_slot_contained(&self, target: &Path) -> Result<PathBuf, XdevError> {
        let raw = if target.is_absolute() {
            target.to_path_buf()
        } else {
            self.canonical_root.join(target)
        };

        let mut normalized = PathBuf::new();
        for comp in raw.components() {
            match comp {
                Component::ParentDir => {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "refusing parent-traversal path outside build root: {}",
                            target.display()
                        ),
                    ));
                }
                Component::CurDir => {}
                other => normalized.push(other.as_os_str()),
            }
        }

        if !normalized.starts_with(&self.canonical_root) || normalized == self.canonical_root {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "refusing invalid symlink slot at or outside build root ({}): {}",
                    self.canonical_root.display(),
                    target.display()
                ),
            ));
        }

        let Some(parent) = normalized.parent() else {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "symlink target has no parent directory: {}",
                    target.display()
                ),
            ));
        };
        if parent != self.canonical_root {
            let _ = self.assert_contained(parent)?;
        }
        Ok(normalized)
    }
}

/// React Native header layout detected inside the extracted `React.xcframework` folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactHeaderLayout {
    /// React Native <= 0.86 (`React-VFS-template.yaml`).
    LegacyVfsTemplate,
    /// React Native >= 0.88 (`ReactNativeHeaders.xcframework/ios-arm64/Headers/module.modulemap`).
    ReactNativeHeadersXcframework,
}

/// Generated header overlay paths shared by SwiftPM compilation targets.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReactHeaderBridge {
    /// Detected RN header packaging layout.
    pub layout: ReactHeaderLayout,
    /// Path to generated `React-VFS.yaml`.
    pub vfs_yaml_path: PathBuf,
    /// Path to generated `ReactAppDelegate.modulemap`.
    pub app_delegate_modulemap_path: PathBuf,
    /// Directory containing React public header namespaces.
    pub react_headers_dir: PathBuf,
    /// Directory containing bare-name forwarding headers (`#import <React/...>`).
    pub react_forwarding_dir: PathBuf,
}

/// Generates RN 0.86 (VFS template) or RN 0.88+ (`ReactNativeHeaders.xcframework` `extern module`)
/// header bridges plus bare-name `<React/...>` forwarding headers inside `output_root`.
///
/// # Errors
///
/// Returns [`XdevError`] when neither RN 0.86 nor RN 0.88+ header layout exists or writes fail.
pub fn prepare_react_header_bridge(
    output_root: &SafeOutputRoot,
    react_xcframework: &Path,
) -> Result<ReactHeaderBridge, XdevError> {
    let vfs_template = react_xcframework.join("React-VFS-template.yaml");
    let vfs_dest = output_root.path().join("React-VFS.yaml");
    let modulemap_dest = output_root.path().join("ReactAppDelegate.modulemap");

    let (layout, react_headers_dir) = if vfs_template.is_file() {
        prepare_legacy_vfs_bridge(
            output_root,
            react_xcframework,
            &vfs_template,
            &vfs_dest,
            &modulemap_dest,
        )?
    } else {
        prepare_rn_headers_bridge(output_root, react_xcframework, &vfs_dest, &modulemap_dest)?
    };

    let react_forwarding_dir = output_root.path().join("Headers").join("ReactForwarding");
    let framework_headers =
        locate_xcframework_subpath(react_xcframework, "React.framework/Headers").unwrap_or_else(
            || {
                react_xcframework
                    .join("ios-arm64")
                    .join("React.framework")
                    .join("Headers")
            },
        );
    if framework_headers.is_dir() {
        write_react_forwarding_headers(output_root, &framework_headers, &react_forwarding_dir)?;
    }

    Ok(ReactHeaderBridge {
        layout,
        vfs_yaml_path: vfs_dest,
        app_delegate_modulemap_path: modulemap_dest,
        react_headers_dir,
        react_forwarding_dir,
    })
}

fn prepare_legacy_vfs_bridge(
    output_root: &SafeOutputRoot,
    react_xcframework: &Path,
    vfs_template: &Path,
    vfs_dest: &Path,
    modulemap_dest: &Path,
) -> Result<(ReactHeaderLayout, PathBuf), XdevError> {
    let raw = fs::read_to_string(vfs_template).map_err(|err| XdevError::io(vfs_template, &err))?;
    let expanded = raw.replace("${ROOT_PATH}", &react_xcframework.to_string_lossy());
    output_root.write_if_changed(vfs_dest, expanded.as_bytes())?;

    let umbrella = react_xcframework
        .join("Headers")
        .join("React_RCTAppDelegate")
        .join("React_RCTAppDelegate-umbrella.h");
    let quoted_umbrella = serde_json::to_string(&umbrella.to_string_lossy())
        .unwrap_or_else(|_| format!("\"{}\"", umbrella.display()));
    let map_text = format!(
        "module React_RCTAppDelegate {{\n  umbrella header {quoted_umbrella}\n  export *\n}}\n"
    );
    output_root.write_if_changed(modulemap_dest, map_text.as_bytes())?;
    Ok((
        ReactHeaderLayout::LegacyVfsTemplate,
        react_xcframework.join("Headers"),
    ))
}

fn prepare_rn_headers_bridge(
    output_root: &SafeOutputRoot,
    react_xcframework: &Path,
    vfs_dest: &Path,
    modulemap_dest: &Path,
) -> Result<(ReactHeaderLayout, PathBuf), XdevError> {
    let Some(parent) = react_xcframework.parent() else {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            "React.xcframework has no parent directory",
        ));
    };
    let rn_headers = locate_xcframework_subpath(
        &parent.join("ReactNativeHeaders.xcframework"),
        "Headers/module.modulemap",
    )
    .and_then(|map_path| map_path.parent().map(Path::to_path_buf))
    .unwrap_or_else(|| {
        parent
            .join("ReactNativeHeaders.xcframework")
            .join("ios-arm64")
            .join("Headers")
    });
    let rn_map = rn_headers.join("module.modulemap");
    if !rn_map.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "neither React-VFS-template.yaml nor ReactNativeHeaders.xcframework found near {}",
                react_xcframework.display()
            ),
        ));
    }
    output_root.write_if_changed(vfs_dest, b"{ 'version': 0, 'roots': [] }\n")?;
    let quoted_map = serde_json::to_string(&rn_map.to_string_lossy())
        .unwrap_or_else(|_| format!("\"{}\"", rn_map.display()));
    let bridge_map = format!("extern module React_RCTAppDelegate {quoted_map}\n");
    output_root.write_if_changed(modulemap_dest, bridge_map.as_bytes())?;
    Ok((ReactHeaderLayout::ReactNativeHeadersXcframework, rn_headers))
}

fn locate_xcframework_subpath(xcframework: &Path, suffix: &str) -> Option<PathBuf> {
    [
        "ios-arm64",
        "ios-arm64_x86_64-simulator",
        "ios-x86_64-simulator",
        "ios-arm64-simulator",
    ]
    .into_iter()
    .map(|slice| xcframework.join(slice).join(suffix))
    .find(|candidate| candidate.exists())
}

fn write_react_forwarding_headers(
    output_root: &SafeOutputRoot,
    framework_headers: &Path,
    forwarding_dir: &Path,
) -> Result<(), XdevError> {
    let entries =
        fs::read_dir(framework_headers).map_err(|err| XdevError::io(framework_headers, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(framework_headers, &err))?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if Path::new(name.as_ref())
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("h"))
        {
            let content = format!("#import <React/{name}>\n");
            output_root.write_if_changed(&forwarding_dir.join(&file_name), content.as_bytes())?;
        }
    }
    Ok(())
}

/// Returns `true` if an Objective-C header contains no C++-only constructs and can be safely
/// exposed through a Swift bridging modulemap.
#[must_use]
pub fn is_swift_importable_objc_header(contents: &str) -> bool {
    const CXX_MARKERS: [&str; 6] = [
        "namespace ",
        "<react/",
        "#include <",
        "std::",
        "__cplusplus",
        "RCTViewComponentView",
    ];
    !CXX_MARKERS.iter().any(|marker| contents.contains(marker))
}

/// Writes `SwiftInterop/<alias>` headers pointing to a Swift target's generated `-Swift.h`.
///
/// When `hide_objc_for_nitro` is `true`, wraps the include with `#pragma push_macro("__OBJC__")` /
/// `#undef __OBJC__` / `#pragma pop_macro("__OBJC__")` to avoid Swift 6.4 recursive `Optional`
/// Clang template crashes on Nitro/MMKV targets.
///
/// # Errors
///
/// Returns [`XdevError`] if writing inside `output_root` fails.
pub fn write_swift_interop_headers(
    output_root: &SafeOutputRoot,
    swift_interop_dir: &Path,
    generated_header_path: &Path,
    aliases: &[String],
    hide_objc_for_nitro: bool,
) -> Result<(), XdevError> {
    let quoted_path = serde_json::to_string(&generated_header_path.to_string_lossy())
        .unwrap_or_else(|_| format!("\"{}\"", generated_header_path.display()));
    let body = if hide_objc_for_nitro {
        format!(
            "#pragma once\n#pragma push_macro(\"__OBJC__\")\n#undef __OBJC__\n#include {quoted_path}\n#pragma pop_macro(\"__OBJC__\")\n"
        )
    } else {
        format!("#pragma once\n#import {quoted_path}\n")
    };

    for alias in aliases {
        output_root.write_if_changed(&swift_interop_dir.join(alias), body.as_bytes())?;
    }
    Ok(())
}

/// Applies the non-mutating Swift 6.4 library-evolution compatibility transform to a copied
/// `ExpoModulesJSI` `JavaScriptError.swift` source.
///
/// # Errors
///
/// Returns [`XdevError`] if the upstream `CppError` extension signature changed unexpectedly.
pub fn transform_expo_jsi_java_script_error(source: &str) -> Result<String, XdevError> {
    const NEEDLE: &str = "extension expo.CppError: Error {\n  public var message: String";
    const REPLACEMENT: &str = "extension expo.CppError: Error {\n  internal var message: String";
    if !source.contains(NEEDLE) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "ExpoModulesJSI JavaScriptError.swift changed; review Swift 6.4 CppError transform",
        ));
    }
    Ok(source.replacen(NEEDLE, REPLACEMENT, 1))
}

/// Cleans emitted `.swiftinterface` files for `ExpoModulesJSI` matching Expo's prebuild script.
#[must_use]
pub fn clean_swiftinterface(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut skipping_objc_ext = false;
    let mut skip_next_usable = false;

    for line in source.lines() {
        if skipping_objc_ext {
            if line == "}" {
                skipping_objc_ext = false;
            }
            continue;
        }
        if line.starts_with("extension __ObjC.") {
            skipping_objc_ext = true;
            continue;
        }
        if line == "@usableFromInline" {
            skip_next_usable = true;
            continue;
        }
        if line.contains("_ConstraintThatIsNotPartOfTheAPIOfThisLibrary") {
            skip_next_usable = false;
            continue;
        }
        if skip_next_usable {
            out.push_str("@usableFromInline\n");
            skip_next_usable = false;
        }
        out.push_str(line);
        out.push('\n');
    }

    out
}

/// Renders a deterministic SwiftPM `Package.swift` manifest for the generated iOS app package.
#[must_use]
pub fn render_app_package_swift(
    app_name: &str,
    deployment_target: &str,
    remote_packages: &[String],
    binary_targets: &BTreeMap<String, String>,
    extra_targets: &[String],
    app_dependencies: &[String],
    app_swift_flags: &[String],
) -> String {
    render_app_package_swift_with_linker_flags(
        app_name,
        deployment_target,
        remote_packages,
        binary_targets,
        extra_targets,
        app_dependencies,
        app_swift_flags,
        &[],
    )
}

/// Renders a deterministic SwiftPM `Package.swift` manifest with optional app-target linker flags.
#[expect(
    clippy::too_many_arguments,
    reason = "direct template rendering across SwiftPM manifest fields"
)]
#[must_use]
pub fn render_app_package_swift_with_linker_flags(
    app_name: &str,
    deployment_target: &str,
    remote_packages: &[String],
    binary_targets: &BTreeMap<String, String>,
    extra_targets: &[String],
    app_dependencies: &[String],
    app_swift_flags: &[String],
    app_linker_flags: &[String],
) -> String {
    let mut lines = vec![
        "// swift-tools-version: 6.0".to_owned(),
        "import PackageDescription".to_owned(),
        String::new(),
        "let package = Package(".to_owned(),
        format!("    name: {app_name:?},"),
        format!("    platforms: [.iOS({deployment_target:?})],"),
        format!("    products: [.library(name: {app_name:?}, targets: [{app_name:?}])],"),
        format!("    dependencies: [{}],", remote_packages.join(", ")),
        "    targets: [".to_owned(),
    ];

    for (target_name, rel_path) in binary_targets {
        lines.push(format!(
            "        .binaryTarget(name: {target_name:?}, path: {rel_path:?}),"
        ));
    }
    for target_snippet in extra_targets {
        lines.push(format!("        {target_snippet},"));
    }

    let deps_json = serde_json::to_string(app_dependencies).unwrap_or_else(|_| "[]".to_owned());
    let flags_json = serde_json::to_string(app_swift_flags).unwrap_or_else(|_| "[]".to_owned());
    lines.push("        .target(".to_owned());
    lines.push(format!("            name: {app_name:?},"));
    lines.push(format!("            dependencies: {deps_json},"));
    if app_linker_flags.is_empty() {
        lines.push(format!(
            "            swiftSettings: [.swiftLanguageMode(.v5), .unsafeFlags({flags_json})]"
        ));
    } else {
        let link_json = serde_json::to_string(app_linker_flags).unwrap_or_else(|_| "[]".to_owned());
        lines.push(format!(
            "            swiftSettings: [.swiftLanguageMode(.v5), .unsafeFlags({flags_json})],"
        ));
        lines.push(format!(
            "            linkerSettings: [.unsafeFlags({link_json})]"
        ));
    }
    lines.push("        ),".to_owned());
    lines.push("    ]".to_owned());
    lines.push(")".to_owned());
    lines.push(String::new());
    lines.join("\n")
}

/// Renders an `xtool.yml` packaging manifest for `xtool dev build` / `xtool dev run`.
#[must_use]
pub fn render_xtool_yml(
    bundle_id: &str,
    info_path: Option<&str>,
    icon_path: Option<&str>,
    resources: &[String],
) -> String {
    let mut lines = vec![
        "version: 1".to_owned(),
        format!("bundleID: {bundle_id:?}"),
        "skipLSP: true".to_owned(),
    ];
    if let Some(info) = info_path {
        lines.push(format!("infoPath: {info:?}"));
    }
    if let Some(icon) = icon_path {
        lines.push(format!("iconPath: {icon:?}"));
    }
    if !resources.is_empty() {
        lines.push("resources:".to_owned());
        for item in resources {
            lines.push(format!("  - {item:?}"));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn safe_output_root_blocks_symlink_escape_into_external_dir() {
        let outer = TempDir::new().unwrap();
        let fake_node_modules = outer.path().join("node_modules");
        fs::create_dir_all(&fake_node_modules).unwrap();
        let build_dir = outer.path().join("build");
        let root = SafeOutputRoot::open_or_create(&build_dir).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&fake_node_modules, build_dir.join("escape")).unwrap();
            let attempt = build_dir.join("escape").join("RNScreen.h");
            let err = root.write_if_changed(&attempt, b"corrupted").unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidArgument);
            assert!(!fake_node_modules.join("RNScreen.h").exists());
        }

        let traversal = build_dir.join("..").join("node_modules").join("bad.h");
        let err_parent = root.write_if_changed(&traversal, b"bad").unwrap_err();
        assert_eq!(err_parent.code(), ErrorCode::InvalidArgument);
    }

    #[test]
    fn prepares_rn88_header_bridge_and_forwarding_headers() {
        let dir = TempDir::new().unwrap();
        let fw_root = dir.path().join("frameworks");
        let react_xc = fw_root.join("React.xcframework");
        let react_h = react_xc
            .join("ios-arm64")
            .join("React.framework")
            .join("Headers");
        fs::create_dir_all(&react_h).unwrap();
        fs::write(react_h.join("RCTConvert.h"), "// header\n").unwrap();

        let rn_headers = fw_root
            .join("ReactNativeHeaders.xcframework")
            .join("ios-arm64")
            .join("Headers");
        fs::create_dir_all(&rn_headers).unwrap();
        fs::write(
            rn_headers.join("module.modulemap"),
            "module React_RCTAppDelegate {}\n",
        )
        .unwrap();

        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let bridge = prepare_react_header_bridge(&out_root, &react_xc).unwrap();
        assert_eq!(
            bridge.layout,
            ReactHeaderLayout::ReactNativeHeadersXcframework
        );
        let map = fs::read_to_string(&bridge.app_delegate_modulemap_path).unwrap();
        assert!(map.starts_with("extern module React_RCTAppDelegate "));
        let fwd = fs::read_to_string(bridge.react_forwarding_dir.join("RCTConvert.h")).unwrap();
        assert_eq!(fwd, "#import <React/RCTConvert.h>\n");
    }

    #[test]
    fn filters_cxx_headers_and_cleans_swiftinterface() {
        assert!(is_swift_importable_objc_header(
            "#import <UIKit/UIKit.h>\n@interface Foo : NSObject\n@end\n"
        ));
        assert!(!is_swift_importable_objc_header(
            "#include <vector>\nnamespace rn {}\n"
        ));

        let cleaned = clean_swiftinterface(
            "public struct A {}\nextension __ObjC.Foo {\n  var x: Int\n}\n@usableFromInline\ninternal func _ConstraintThatIsNotPartOfTheAPIOfThisLibrary()\npublic struct B {}\n",
        );
        assert!(cleaned.contains("public struct A {}"));
        assert!(cleaned.contains("public struct B {}"));
        assert!(!cleaned.contains("__ObjC"));
        assert!(!cleaned.contains("_ConstraintThatIsNotPartOfTheAPIOfThisLibrary"));
    }

    #[test]
    fn transforms_expo_jsi_error_helper_and_generates_nitro_interop_header() {
        let src = "extension expo.CppError: Error {\n  public var message: String { \"\" }\n}\n";
        let transformed = transform_expo_jsi_java_script_error(src).unwrap();
        assert!(transformed.contains("internal var message: String"));

        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        write_swift_interop_headers(
            &root,
            &dir.path().join("SwiftInterop"),
            Path::new("/derived/NitroMmkv-Swift.h"),
            &["NitroMmkv-Swift.h".to_owned()],
            true,
        )
        .unwrap();
        let body = fs::read_to_string(dir.path().join("SwiftInterop/NitroMmkv-Swift.h")).unwrap();
        assert!(body.contains("#undef __OBJC__"));
    }

    #[test]
    fn computes_relative_paths_across_sibling_and_nested_directories() {
        assert_eq!(
            relative_path(
                Path::new("/tmp/build/app"),
                Path::new("/tmp/build/frameworks/React.xcframework")
            ),
            PathBuf::from("../frameworks/React.xcframework")
        );
        assert_eq!(
            relative_path(
                Path::new("/tmp/build/packages/ExpoModulesJSI"),
                Path::new("/tmp/build/frameworks/React.xcframework")
            ),
            PathBuf::from("../../frameworks/React.xcframework")
        );
        assert_eq!(
            relative_path(Path::new("/tmp/a/b"), Path::new("/tmp/a/b")),
            PathBuf::from(".")
        );
        assert_eq!(
            relative_path(Path::new("/tmp/a"), Path::new("/tmp/a/sub/file.txt")),
            PathBuf::from("sub/file.txt")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_directory_escape() {
        let dir = TempDir::new().unwrap();
        let outside = dir.path().join("outside");
        let build = dir.path().join("build");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&build).unwrap();
        std::os::unix::fs::symlink(&outside, build.join("escape_dir")).unwrap();

        let root = SafeOutputRoot::open_or_create(&build).unwrap();
        assert_eq!(
            root.assert_contained(Path::new("escape_dir"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            root.write_if_changed(Path::new("escape_dir/pwn.txt"), b"x")
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
    }

    #[cfg(unix)]
    #[test]
    fn link_readonly_refreshes_external_dir_symlink_and_blocks_escapes() {
        let dir = TempDir::new().unwrap();
        let outside_a = dir.path().join("outside_a");
        let outside_b = dir.path().join("outside_b");
        let build = dir.path().join("build");
        fs::create_dir_all(&outside_a).unwrap();
        fs::create_dir_all(&outside_b).unwrap();
        fs::write(outside_a.join("Header.h"), b"a").unwrap();
        fs::write(outside_b.join("Header.h"), b"b").unwrap();

        let root = SafeOutputRoot::open_or_create(&build).unwrap();
        let slot = Path::new("Headers/safeareacontext");

        // Initial creation + idempotent refresh + retargeting of a directory symlink succeed.
        let linked = root.link_readonly(&outside_a, slot).unwrap();
        assert_eq!(fs::read_link(&linked).unwrap(), outside_a);
        root.link_readonly(&outside_a, slot).unwrap();
        root.link_readonly(&outside_b, slot).unwrap();
        assert_eq!(fs::read_link(&linked).unwrap(), outside_b);
        assert_eq!(fs::read(outside_a.join("Header.h")).unwrap(), b"a");

        // Top-level symlink directly under build root succeeds.
        root.link_readonly(&outside_a, Path::new("top_link"))
            .unwrap();

        // Attempting to symlink inside an existing external directory symlink is blocked.
        assert_eq!(
            root.link_readonly(&outside_a, Path::new("Headers/safeareacontext/nested"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        // Root overwrite and parent traversal are blocked.
        for bad in [Path::new("."), Path::new("../escape")] {
            assert_eq!(
                root.link_readonly(&outside_a, bad).unwrap_err().code(),
                ErrorCode::InvalidArgument
            );
        }

        // open_subdir works on contained subdirs and rejects external symlink dirs.
        let sub = root.open_subdir(Path::new("nested/dir")).unwrap();
        assert!(sub.path().starts_with(root.path()));
        std::os::unix::fs::symlink(&outside_a, build.join("escape_sub")).unwrap();
        assert_eq!(
            root.open_subdir(Path::new("escape_sub"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
    }
}
