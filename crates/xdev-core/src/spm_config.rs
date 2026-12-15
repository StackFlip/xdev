//! Parser and evaluator for Expo `spm.config.json` manifests (ADR-002).
//!
//! Covers both in-package `spm.config.json` files and Expo's `external-configs/ios/<pkg>/`
//! manifests shipped inside `expo-modules-autolinking`, including `autolinkWhen` build switches
//! and `${PACKAGE_VERSION}` / `${REACT_NATIVE_MINOR_VERSION}` compiler flag expansion.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::error::{ErrorCode, XdevError};
use crate::model::BuildConfiguration;

/// Upper bound on a single `spm.config.json` file (2 MiB).
pub const SPM_CONFIG_BYTES_MAX: u64 = 2 * 1024 * 1024;

/// Root `spm.config.json` document.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct SpmConfig {
    /// Declared SwiftPM products exported by this package.
    #[serde(default)]
    pub products: Vec<SpmProduct>,
}

/// Product entry inside `spm.config.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmProduct {
    /// SwiftPM product / framework name.
    pub name: String,
    /// Optional codegen header directory alias (for example `rnscreens`).
    #[serde(default)]
    pub codegen_name: Option<String>,
    /// Optional Podfile property switch controlling whether this product links.
    #[serde(default)]
    pub autolink_when: Option<AutolinkWhen>,
    /// When `true`, the product is always compiled from source rather than shipped as a prebuilt XCFramework.
    #[serde(default)]
    pub source_only: bool,
    /// Swift language versions declared by the product (e.g. `["6.0"]`).
    #[serde(default)]
    pub swift_language_versions: Vec<String>,
    /// Header names or globs to exclude from the product's generated Clang modulemap umbrella.
    #[serde(default)]
    pub exclude_from_umbrella: Vec<String>,
    /// SwiftPM targets composing this product.
    #[serde(default)]
    pub targets: Vec<SpmTarget>,
    /// Optional remote Swift package dependencies referenced by targets.
    #[serde(default)]
    pub spm_packages: Vec<SpmPackageDep>,
}

/// Target layout metadata extracted from a sibling checked-in SwiftPM `Package.swift`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageSwiftTargetLayout {
    /// SwiftPM target name declared in `.target(name: ...)`.
    pub name: String,
    /// Optional target root directory relative to the package root.
    pub path: Option<String>,
    /// Optional explicit `sources:` entries relative to the target root.
    pub sources: Vec<String>,
    /// Optional `exclude:` entries relative to the target root.
    pub exclude: Vec<String>,
    /// Optional `publicHeadersPath:` directory relative to the target root.
    pub public_headers_path: Option<String>,
    /// Sibling target names listed as string literals in `dependencies: [...]`.
    pub local_dependencies: Vec<String>,
    /// Optional `resources:` entries declared on the SwiftPM target.
    pub resources: Vec<SpmResource>,
    /// Simple `-D` compiler defines parsed from `cSettings: [.define(...)]`.
    pub c_defines: Vec<String>,
}

/// Autolinking gate condition matching Expo's SwiftPM `autolinkWhen` contract.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutolinkWhen {
    /// Key inside `ios/Podfile.properties.json`.
    #[serde(default)]
    pub podfile_property: Option<String>,
    /// Link unless the property equals this value.
    #[serde(default)]
    pub disabled_value: Option<String>,
    /// Link only when the property equals this value.
    #[serde(default)]
    pub equals: Option<String>,
    /// Link only when a CocoaPods pod with this name is declared or installed.
    #[serde(default)]
    pub pod_name: Option<String>,
    /// Link only when an npm package with this name is installed.
    #[serde(default)]
    pub npm_package: Option<String>,
}

impl AutolinkWhen {
    /// Evaluates whether the condition enables autolinking given `Podfile.properties.json`,
    /// declared CocoaPods names, and installed npm packages (matching Expo's precedence:
    /// `podName`, then `npmPackage`, then `podfileProperty`).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when both `disabledValue` and `equals` are set (invalid per Expo spec).
    pub fn is_enabled_in(
        &self,
        properties: &BTreeMap<String, String>,
        declared_pods: &BTreeSet<String>,
        installed_packages: &BTreeSet<String>,
    ) -> Result<bool, XdevError> {
        if let Some(pod) = &self.pod_name {
            return Ok(declared_pods.contains(pod.as_str()));
        }
        if let Some(pkg) = &self.npm_package {
            return Ok(installed_packages.contains(pkg.as_str()));
        }
        let Some(prop) = &self.podfile_property else {
            return Ok(false);
        };
        if self.disabled_value.is_some() && self.equals.is_some() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("autolinkWhen for '{prop}' cannot declare both disabledValue and equals"),
            ));
        }
        let actual = properties.get(prop).map(String::as_str);
        if let Some(disabled) = &self.disabled_value {
            return Ok(actual != Some(disabled.as_str()));
        }
        if let Some(expected) = &self.equals {
            return Ok(actual == Some(expected.as_str()));
        }
        Ok(true)
    }

    /// Evaluates whether the condition enables autolinking given `Podfile.properties.json` values.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when both `disabledValue` and `equals` are set (invalid per Expo spec).
    pub fn is_enabled(&self, properties: &BTreeMap<String, String>) -> Result<bool, XdevError> {
        self.is_enabled_in(properties, &BTreeSet::new(), &BTreeSet::new())
    }
}

/// Nested version specification inside `spmPackages[].version`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmPackageVersion {
    /// Exact tag or semantic version string.
    #[serde(default)]
    pub exact: Option<String>,
    /// Minimum semantic version constraint (`from:`).
    #[serde(default)]
    pub from: Option<String>,
    /// Git branch name.
    #[serde(default)]
    pub branch: Option<String>,
    /// Git commit SHA (`revision:`).
    #[serde(default)]
    pub revision: Option<String>,
}

/// Text replacement applied to a remote package's `Package.swift` before SwiftPM builds it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmManifestPatch {
    /// Exact substring to match inside the upstream `Package.swift`.
    pub find: String,
    /// Replacement string substituted for the matched substring.
    pub replace: String,
}

/// Conditional manifest-patch variant selected by a `Podfile.properties.json` switch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmPackageVariant {
    /// Variant directory suffix name (e.g. `"core"`).
    pub name: String,
    /// Podfile property condition activating this variant.
    pub when: AutolinkWhen,
    /// Manifest patches replacing the package's default `manifestPatches` when active.
    #[serde(default)]
    pub manifest_patches: Vec<SpmManifestPatch>,
}

/// Remote SwiftPM package entry inside `spmPackages`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmPackageDep {
    /// Repository URL.
    #[serde(deserialize_with = "read_package_url")]
    pub url: String,
    /// Product name exported by the package.
    pub product_name: String,
    /// Optional SwiftPM package identity override (defaults to URL slug without `.git`).
    #[serde(default)]
    pub package_name: Option<String>,
    /// Upstream Expo nested version object (`{ exact | from | branch | revision }`).
    #[serde(default)]
    pub version: Option<SpmPackageVersion>,
    /// Optional legacy flat exact version pin.
    #[serde(default)]
    pub exact: Option<String>,
    /// Optional legacy flat minimum version constraint.
    #[serde(default)]
    pub from: Option<String>,
    /// Optional legacy flat Git branch name.
    #[serde(default)]
    pub branch: Option<String>,
    /// Optional legacy flat Git commit SHA.
    #[serde(default)]
    pub revision: Option<String>,
    /// Optional Podfile property gate.
    #[serde(default)]
    pub autolink_when: Option<AutolinkWhen>,
    /// Optional exact-text `Package.swift` replacements staged into a local package copy.
    #[serde(default)]
    pub manifest_patches: Vec<SpmManifestPatch>,
    /// Optional Podfile-gated variant patches overriding `manifest_patches`.
    #[serde(default)]
    pub variants: Vec<SpmPackageVariant>,
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|val| !val.is_empty())
}

impl SpmPackageDep {
    /// Returns the effective `exact` version pin from nested `version.exact` or flat `exact`.
    #[must_use]
    pub fn effective_exact(&self) -> Option<&str> {
        non_empty_trimmed(self.version.as_ref().and_then(|v| v.exact.as_deref()))
            .or_else(|| non_empty_trimmed(self.exact.as_deref()))
    }

    /// Returns the effective `from` version bound from nested `version.from` or flat `from`.
    #[must_use]
    pub fn effective_from(&self) -> Option<&str> {
        non_empty_trimmed(self.version.as_ref().and_then(|v| v.from.as_deref()))
            .or_else(|| non_empty_trimmed(self.from.as_deref()))
    }

    /// Returns the effective Git branch from nested `version.branch` or flat `branch`.
    #[must_use]
    pub fn effective_branch(&self) -> Option<&str> {
        non_empty_trimmed(self.version.as_ref().and_then(|v| v.branch.as_deref()))
            .or_else(|| non_empty_trimmed(self.branch.as_deref()))
    }

    /// Returns the effective Git revision SHA from nested `version.revision` or flat `revision`.
    #[must_use]
    pub fn effective_revision(&self) -> Option<&str> {
        non_empty_trimmed(self.version.as_ref().and_then(|v| v.revision.as_deref()))
            .or_else(|| non_empty_trimmed(self.revision.as_deref()))
    }

    /// Returns the active `(variant_name, patches)` pair for `podfile_props`.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if a variant's `autolinkWhen` specification is invalid.
    pub fn active_manifest_patches<'a>(
        &'a self,
        podfile_props: &BTreeMap<String, String>,
    ) -> Result<(Option<&'a str>, &'a [SpmManifestPatch]), XdevError> {
        for variant in &self.variants {
            if variant.when.is_enabled(podfile_props)? {
                return Ok((
                    Some(variant.name.as_str()),
                    variant.manifest_patches.as_slice(),
                ));
            }
        }
        Ok((None, self.manifest_patches.as_slice()))
    }
}

/// Applies exact substring replacements to a remote package's `Package.swift`.
///
/// # Errors
///
/// Returns [`XdevError`] with [`ErrorCode::InvalidManifest`] if any `find` pattern is absent.
pub fn apply_spm_manifest_patches(
    content: &str,
    patches: &[SpmManifestPatch],
    package_identity: &str,
) -> Result<String, XdevError> {
    let mut updated = content.to_owned();
    for patch in patches {
        if !updated.contains(&patch.find) {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "cannot patch Package.swift for '{package_identity}': pattern {:?} not found",
                    patch.find
                ),
            ));
        }
        updated = updated.replacen(&patch.find, &patch.replace, 1);
    }
    Ok(updated)
}

// These URLs are copied into generated manifests and the JSON build plan.
fn read_package_url<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let url = <String as serde::Deserialize>::deserialize(deserializer)?;
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split('/').next().unwrap_or_default();
        if rest.contains(['?', '#'])
            || (authority.contains('@') && !(scheme == "ssh" && authority.starts_with("git@")))
        {
            return Err(serde::de::Error::custom(
                "SwiftPM package URL must not contain credentials, queries or fragments",
            ));
        }
    }
    Ok(url)
}

/// Header or directory mapping rule inside an `spm.config.json` target.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmFileMapping {
    /// Optional mapping type (`symlink` for directory alias, omitted for header glob link).
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// Source glob or relative header directory.
    pub from: String,
    /// Destination path template (may contain `{filename}`).
    pub to: String,
}

/// Compiler flag declaration supporting flat arrays or per-language/per-config objects.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum SpmCompilerFlags {
    /// Flat list applied to both C and C++ compilation units.
    List(Vec<String>),
    /// Structured `{ common, debug, release }` flag set.
    Structured(SpmStructuredFlags),
}

/// Structured compiler flag object inside `spm.config.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct SpmStructuredFlags {
    /// Common flags applied across configurations.
    #[serde(default)]
    pub common: Option<SpmCommonFlags>,
    /// Debug-only flags.
    #[serde(default)]
    pub debug: Vec<String>,
    /// Release-only flags.
    #[serde(default)]
    pub release: Vec<String>,
}

/// Common flags shared across configurations (flat list or `{ c, cxx }` split).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum SpmCommonFlags {
    /// Applied to both C and C++.
    List(Vec<String>),
    /// Separate C and C++ lists.
    ByLanguage {
        /// C-specific flags.
        #[serde(default)]
        c: Vec<String>,
        /// C++-specific flags.
        #[serde(default)]
        cxx: Vec<String>,
    },
}

/// Expanded C and C++ compiler flag vectors for a single target.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedCompilerFlags {
    /// C compiler flags.
    pub c: Vec<String>,
    /// C++ compiler flags.
    pub cxx: Vec<String>,
}

/// Swift-to-ObjC generated header alias mapping for mixed Swift/ObjC pods.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmSwiftHeader {
    /// Swift target whose generated `<target>-Swift.h` is exposed.
    pub target: String,
    /// Relative alias header paths written under `Headers/SwiftInterop/`.
    #[serde(default)]
    pub names: Vec<String>,
}

/// Resource entry declared on an `spm.config.json` target.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmResource {
    /// File path or glob relative to the npm package root.
    pub path: String,
    /// SwiftPM resource rule (`copy` or `process`); defaults to `copy`.
    #[serde(default, alias = "type")]
    pub rule: Option<String>,
}

/// Target entry inside an `spm.config.json` product.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpmTarget {
    /// SwiftPM target name.
    pub name: String,
    /// Target kind (`swift`, `objc`, `cpp`, `c`, `asm`, `framework`, etc.).
    #[serde(rename = "type")]
    pub kind: String,
    /// Optional npm package shipping a `framework` binary target (resolved relative to package root).
    #[serde(default)]
    pub package: Option<String>,
    /// Single source root relative to package root.
    #[serde(default)]
    pub path: Option<String>,
    /// Multiple source roots relative to package root.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// Source file glob pattern.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Excluded relative path globs.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Target or package dependencies.
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Header/directory mapping rules.
    #[serde(default)]
    pub file_mapping: Vec<SpmFileMapping>,
    /// Extra header include directories relative to target roots.
    #[serde(default)]
    pub include_directories: Vec<String>,
    /// C/C++ compiler flags.
    #[serde(default)]
    pub compiler_flags: Option<SpmCompilerFlags>,
    /// Extra Swift compiler flags.
    #[serde(default)]
    pub swift_flags: Vec<String>,
    /// Apple system frameworks to link.
    #[serde(default)]
    pub linked_frameworks: Vec<String>,
    /// System libraries to link (for example `z`, `bz2`, `c++`).
    #[serde(default)]
    pub linked_libraries: Vec<String>,
    /// Optional Objective-C bridging header relative to package root (for Swift targets).
    #[serde(default)]
    pub bridging_header: Option<String>,
    /// Optional Clang module name for the generated Objective-C bridging modulemap
    /// (defaults to `<target>_Bridge` when omitted).
    #[serde(default)]
    pub bridge_module_name: Option<String>,
    /// Optional Swift generated header aliases exposed to Objective-C targets.
    #[serde(default)]
    pub swift_header: Option<SpmSwiftHeader>,
    /// Optional remote SwiftPM product names (for example `SwiftUIIntrospect`, `Reachability`).
    #[serde(default)]
    pub products: Vec<String>,
    /// Optional additional source files relative to package root (for example `vendor/bspatch/bspatch.c`).
    #[serde(default)]
    pub extra_sources: Vec<String>,
    /// Optional resource files or globs copied/processed into the SwiftPM target bundle.
    #[serde(default)]
    pub resources: Vec<SpmResource>,
}

fn read_capped_bytes(path: &Path, label: &str) -> Result<Vec<u8>, XdevError> {
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let meta = file.metadata().map_err(|err| XdevError::io(path, &err))?;
    if meta.len() > SPM_CONFIG_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "{label} exceeds {SPM_CONFIG_BYTES_MAX} bytes: {}",
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(SPM_CONFIG_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| XdevError::io(path, &err))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > SPM_CONFIG_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("{label} exceeded {SPM_CONFIG_BYTES_MAX} bytes while reading"),
        ));
    }
    Ok(bytes)
}

/// Reads and parses an `spm.config.json` file with a strict [`SPM_CONFIG_BYTES_MAX`] cap.
///
/// # Errors
///
/// Returns [`XdevError`] when reading fails, the file exceeds [`SPM_CONFIG_BYTES_MAX`],
/// or the JSON is invalid.
pub fn read_spm_config(path: &Path) -> Result<SpmConfig, XdevError> {
    let bytes = read_capped_bytes(path, "spm.config.json")?;
    serde_json::from_slice(&bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid JSON in {}: {err}", path.display()),
        )
    })
}

/// Reads `.target(...)` layout metadata from `<pkg_root>/Package.swift` when present.
///
/// Expo SDK 58+/59+ packages omit `path`, `sources`, `exclude`, `publicHeadersPath`,
/// `resources`, and simple defines from `spm.config.json` when a checked-in `Package.swift`
/// acts as the authoritative target layout.
///
/// # Errors
///
/// Returns [`XdevError`] when reading `Package.swift` fails or exceeds [`SPM_CONFIG_BYTES_MAX`].
pub fn read_package_swift_layouts(
    pkg_root: &Path,
) -> Result<BTreeMap<String, PackageSwiftTargetLayout>, XdevError> {
    let manifest_path = pkg_root.join("Package.swift");
    if !manifest_path.is_file() {
        return Ok(BTreeMap::new());
    }
    let bytes = read_capped_bytes(&manifest_path, "Package.swift")?;
    let raw = String::from_utf8(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "non-UTF-8 Package.swift in {}: {err}",
                manifest_path.display()
            ),
        )
    })?;
    Ok(parse_package_swift_layouts(&raw))
}

fn parse_package_swift_layouts(raw: &str) -> BTreeMap<String, PackageSwiftTargetLayout> {
    let stripped = strip_swift_comments(raw);
    let bytes = stripped.as_bytes();
    let mut layouts = BTreeMap::new();
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while let Some(&b) = bytes.get(i) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if let Some((body, next_idx)) = match_dot_call(&stripped, i, ".target") {
            if let Some(layout) = parse_swift_target_body(body) {
                layouts.insert(layout.name.clone(), layout);
            }
            i = next_idx;
            continue;
        }
        i += 1;
    }
    layouts
}

fn strip_swift_comments(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while let Some(&b) = bytes.get(i) {
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
        } else if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while let Some(&c) = bytes.get(i) {
                if c == b'\n' {
                    break;
                }
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = skip_block_comment(bytes, i + 2);
            out.push(b' ');
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_owned())
}

fn skip_block_comment(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    i
}

fn match_dot_call<'a>(src: &'a str, dot_idx: usize, prefix: &str) -> Option<(&'a str, usize)> {
    let rest = src.get(dot_idx..)?.strip_prefix(prefix)?;
    let prev = dot_idx
        .checked_sub(1)
        .and_then(|idx| src.as_bytes().get(idx).copied());
    if prev.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let after_kw = src.len() - rest.len();
    let trimmed = rest.trim_start();
    let open_idx = after_kw + (rest.len() - trimmed.len());
    if !trimmed.starts_with('(') {
        return None;
    }
    extract_balanced_delimited(src, open_idx, b'(', b')')
}

fn extract_dot_package_url(body: &str) -> Option<String> {
    let stripped = strip_swift_comments(body);
    for arg in split_top_level_comma(&stripped) {
        if let Some((key, val)) = arg.split_once(':')
            && key.trim() == "url"
        {
            return parse_swift_string(val);
        }
    }
    None
}

fn spm_url_identity_lower(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or(trimmed);
    last.strip_suffix(".git")
        .unwrap_or(last)
        .to_ascii_lowercase()
}

/// Rewrites remote `.package(url: ...)` declarations in a staged `Package.swift` to local
/// `.package(path: ...)` references when their lowercase package identity matches an override.
#[must_use]
pub fn rewrite_patched_manifest_local_deps(
    content: &str,
    local_paths_by_identity: &BTreeMap<String, String>,
) -> String {
    if local_paths_by_identity.is_empty() {
        return content.to_owned();
    }
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut last_copied = 0usize;
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while let Some(&b) = bytes.get(i) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i = skip_line_comment(bytes, i + 2);
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = skip_block_comment(bytes, i + 2);
        } else if b == b'.'
            && let Some((body, next_idx)) = match_dot_call(content, i, ".package")
        {
            if let Some(url) = extract_dot_package_url(body)
                && let Some(rel_path) = local_paths_by_identity.get(&spm_url_identity_lower(&url))
            {
                out.push_str(content.get(last_copied..i).unwrap_or_default());
                out.push_str(".package(path: \"");
                for ch in rel_path.escape_debug() {
                    out.push(ch);
                }
                out.push_str("\")");
                last_copied = next_idx;
            }
            i = next_idx;
        } else {
            i += 1;
        }
    }
    out.push_str(content.get(last_copied..).unwrap_or_default());
    out
}

fn skip_line_comment(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&c) = bytes.get(i) {
        if c == b'\n' {
            break;
        }
        i += 1;
    }
    i
}

fn extract_balanced_delimited(
    src: &str,
    open_idx: usize,
    open: u8,
    close: u8,
) -> Option<(&str, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(open_idx) != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open_idx;
    let mut in_string = false;
    let mut escaped = false;
    while let Some(&b) = bytes.get(i) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if b == b'"' {
            in_string = true;
        } else if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                let inner = src.get(open_idx + 1..i)?;
                return Some((inner, i + 1));
            }
        }
        i += 1;
    }
    None
}

fn push_trimmed_chunk<'a>(parts: &mut Vec<&'a str>, chunk: Option<&'a str>) {
    if let Some(trimmed) = chunk.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(trimmed);
    }
}

fn split_top_level_comma(src: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, b) in src.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b',' if paren == 0 && bracket == 0 && brace == 0 => {
                push_trimmed_chunk(&mut parts, src.get(start..idx));
                start = idx + 1;
            }
            _ => {}
        }
    }
    push_trimmed_chunk(&mut parts, src.get(start..));
    parts
}

fn parse_swift_target_body(body: &str) -> Option<PackageSwiftTargetLayout> {
    let mut layout = PackageSwiftTargetLayout::default();
    for arg in split_top_level_comma(body) {
        let Some((key, val)) = arg.split_once(':') else {
            continue;
        };
        let value = val.trim();
        match key.trim() {
            "name" => {
                if let Some(parsed) = parse_swift_string(value) {
                    layout.name = parsed;
                }
            }
            "path" => layout.path = parse_swift_string(value),
            "publicHeadersPath" => layout.public_headers_path = parse_swift_string(value),
            "dependencies" => layout.local_dependencies = parse_swift_string_array(value),
            "sources" => layout.sources = parse_swift_string_array(value),
            "exclude" => layout.exclude = parse_swift_string_array(value),
            "resources" => layout.resources = parse_swift_resources(value),
            "cSettings" => layout.c_defines = parse_swift_c_defines(value),
            _ => {}
        }
    }
    (!layout.name.is_empty()).then_some(layout)
}

fn parse_swift_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            other => out.push(other),
        }
    }
    Some(out)
}

fn parse_swift_string_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some((inner, _)) = extract_balanced_delimited(trimmed, 0, b'[', b']') else {
        return Vec::new();
    };
    split_top_level_comma(inner)
        .into_iter()
        .filter_map(parse_swift_string)
        .collect()
}

fn parse_swift_resources(raw: &str) -> Vec<SpmResource> {
    let trimmed = raw.trim();
    let Some((inner, _)) = extract_balanced_delimited(trimmed, 0, b'[', b']') else {
        return Vec::new();
    };
    let mut resources = Vec::new();
    for item in split_top_level_comma(inner) {
        let (rule, rest) = if let Some(r) = item.strip_prefix(".copy") {
            ("copy", r)
        } else if let Some(r) = item.strip_prefix(".process") {
            ("process", r)
        } else {
            continue;
        };
        let rest_trim = rest.trim_start();
        if let Some((args, _)) = extract_balanced_delimited(rest_trim, 0, b'(', b')')
            && let Some(first) = split_top_level_comma(args).into_iter().next()
            && let Some(path) = parse_swift_string(first)
        {
            resources.push(SpmResource {
                path,
                rule: Some(rule.to_owned()),
            });
        }
    }
    resources
}

fn parse_swift_c_defines(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some((inner, _)) = extract_balanced_delimited(trimmed, 0, b'[', b']') else {
        return Vec::new();
    };
    let mut defines = Vec::new();
    for item in split_top_level_comma(inner) {
        let Some(rest) = item.strip_prefix(".define") else {
            continue;
        };
        let rest_trim = rest.trim_start();
        let Some((args_str, _)) = extract_balanced_delimited(rest_trim, 0, b'(', b')') else {
            continue;
        };
        let args = split_top_level_comma(args_str);
        let Some(key) = args.first().and_then(|s| parse_swift_string(s)) else {
            continue;
        };
        let value = args
            .get(1)
            .and_then(|second| second.split_once(':'))
            .filter(|(label, _)| label.trim() == "to")
            .and_then(|(_, rhs)| parse_swift_string(rhs));
        match value {
            Some(val) => defines.push(format!("-D{key}={val}")),
            None => defines.push(format!("-D{key}")),
        }
    }
    defines
}

/// Resolves and expands `${VAR}` placeholders in a target's compiler flags.
///
/// # Errors
///
/// Returns [`XdevError`] if a flag references an undefined `${VAR}` placeholder.
pub fn resolve_compiler_flags(
    target_name: &str,
    raw: Option<&SpmCompilerFlags>,
    configuration: BuildConfiguration,
    variables: &BTreeMap<String, String>,
) -> Result<ResolvedCompilerFlags, XdevError> {
    let Some(flags) = raw else {
        return Ok(ResolvedCompilerFlags::default());
    };
    let (raw_c, raw_cxx) = match flags {
        SpmCompilerFlags::List(items) => (items.clone(), items.clone()),
        SpmCompilerFlags::Structured(structured) => {
            let (mut c_list, mut cxx_list) = match &structured.common {
                None => (Vec::new(), Vec::new()),
                Some(SpmCommonFlags::List(items)) => (items.clone(), items.clone()),
                Some(SpmCommonFlags::ByLanguage { c, cxx }) => (c.clone(), cxx.clone()),
            };
            let cfg_flags = match configuration {
                BuildConfiguration::Debug => &structured.debug,
                BuildConfiguration::Release => &structured.release,
            };
            c_list.extend(cfg_flags.iter().cloned());
            cxx_list.extend(cfg_flags.iter().cloned());
            (c_list, cxx_list)
        }
    };

    let mut resolved = ResolvedCompilerFlags::default();
    for flag in raw_c {
        resolved
            .c
            .push(expand_flag_vars(target_name, &flag, variables)?);
    }
    for flag in raw_cxx {
        resolved
            .cxx
            .push(expand_flag_vars(target_name, &flag, variables)?);
    }
    Ok(resolved)
}

fn expand_flag_vars(
    target_name: &str,
    raw: &str,
    variables: &BTreeMap<String, String>,
) -> Result<String, XdevError> {
    let unescaped = raw.replace("\\\"", "\"");
    let mut out = String::with_capacity(unescaped.len());
    let mut rest = unescaped.as_str();

    while let Some(start) = rest.find("${") {
        if let Some(prefix) = rest.get(..start) {
            out.push_str(prefix);
        }
        let Some(after_open) = rest.get(start + 2..) else {
            break;
        };
        let Some(end) = after_open.find('}') else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("unterminated variable placeholder in target '{target_name}': {raw}"),
            ));
        };
        let var_name = after_open.get(..end).unwrap_or("");
        let Some(value) = variables.get(var_name) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("unknown spm.config variable '${{{var_name}}}' in target '{target_name}'"),
            ));
        };
        out.push_str(value);
        rest = after_open.get(end + 1..).unwrap_or("");
    }

    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_compiler_flags_and_expands_variables() {
        let json = r#"{
            "products": [{
                "name": "RNReanimated",
                "codegenName": "rnreanimated",
                "targets": [{
                    "name": "RNReanimated",
                    "type": "objc",
                    "path": "apple",
                    "compilerFlags": {
                        "common": {
                            "c": ["-DVERSION=\"${PACKAGE_VERSION}\""],
                            "cxx": ["-DRN_MINOR=${REACT_NATIVE_MINOR_VERSION}"]
                        },
                        "debug": ["-DDEBUG=1"],
                        "release": ["-DNDEBUG=1"]
                    }
                }]
            }]
        }"#;
        let cfg: SpmConfig = serde_json::from_str(json).unwrap();
        let vars = BTreeMap::from([
            ("PACKAGE_VERSION".to_owned(), "4.7.1".to_owned()),
            ("REACT_NATIVE_MINOR_VERSION".to_owned(), "88".to_owned()),
        ]);
        let target = &cfg.products[0].targets[0];
        let flags = resolve_compiler_flags(
            &target.name,
            target.compiler_flags.as_ref(),
            BuildConfiguration::Debug,
            &vars,
        )
        .unwrap();
        assert_eq!(flags.c, vec!["-DVERSION=\"4.7.1\"", "-DDEBUG=1"]);
        assert_eq!(flags.cxx, vec!["-DRN_MINOR=88", "-DDEBUG=1"]);
    }

    #[test]
    fn evaluates_autolink_when_switches_and_rejects_ambiguous_spec() {
        let props = BTreeMap::from([("expo-sqlite.useVec".to_owned(), "true".to_owned())]);
        let eq_rule = AutolinkWhen {
            podfile_property: Some("expo-sqlite.useVec".to_owned()),
            equals: Some("true".to_owned()),
            ..Default::default()
        };
        assert!(eq_rule.is_enabled(&props).unwrap());

        let disabled_rule = AutolinkWhen {
            podfile_property: Some("expo-image.disable-libdav1d".to_owned()),
            disabled_value: Some("true".to_owned()),
            ..Default::default()
        };
        assert!(disabled_rule.is_enabled(&props).unwrap());

        let invalid = AutolinkWhen {
            podfile_property: Some("x".to_owned()),
            disabled_value: Some("true".to_owned()),
            equals: Some("false".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            invalid.is_enabled(&props).unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
        assert!(!AutolinkWhen::default().is_enabled(&props).unwrap());
    }

    #[test]
    fn evaluates_source_only_and_pod_or_package_autolink_when() {
        let cfg: SpmConfig = serde_json::from_str(
            r#"{
                "products": [
                    { "name": "ExpoModulesCore" },
                    {
                        "name": "ExpoModulesWorkletsAdapter",
                        "sourceOnly": true,
                        "autolinkWhen": { "podName": "RNWorklets" }
                    },
                    {
                        "name": "OptionalByNpm",
                        "autolinkWhen": { "npmPackage": "react-native-worklets" }
                    }
                ]
            }"#,
        )
        .unwrap();
        assert!(!cfg.products[0].source_only);
        assert!(cfg.products[1].source_only);
        let empty = BTreeMap::new();
        let pods = BTreeSet::from(["RNWorklets".to_owned()]);
        let pkgs = BTreeSet::from(["react-native-worklets".to_owned()]);
        let w1 = cfg.products[1].autolink_when.as_ref().unwrap();
        assert!(!w1.is_enabled_in(&empty, &BTreeSet::new(), &pkgs).unwrap());
        assert!(w1.is_enabled_in(&empty, &pods, &BTreeSet::new()).unwrap());
        let w2 = cfg.products[2].autolink_when.as_ref().unwrap();
        assert!(!w2.is_enabled_in(&empty, &pods, &BTreeSet::new()).unwrap());
        assert!(w2.is_enabled_in(&empty, &BTreeSet::new(), &pkgs).unwrap());
    }

    #[test]
    fn rejects_unknown_compiler_flag_variable() {
        let flags = SpmCompilerFlags::List(vec!["-DFOO=${MISSING}".to_owned()]);
        let err = resolve_compiler_flags(
            "TargetA",
            Some(&flags),
            BuildConfiguration::Debug,
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);
    }

    #[test]
    fn credentials_cannot_enter_generated_swiftpm_clauses() {
        let result = serde_json::from_str::<SpmPackageDep>(
            r#"{"url":"https://user:opaque@example.org/package.git","productName":"Demo"}"#,
        );
        let err = result.unwrap_err();
        assert!(!err.to_string().contains("opaque"));
    }

    #[test]
    fn parses_target_resources_with_rule_or_type_alias() {
        let cfg: SpmConfig = serde_json::from_str(
            r#"{
                "products": [{
                    "name": "Demo",
                    "targets": [
                        {
                            "type": "objc",
                            "name": "RNSVG",
                            "resources": [
                                { "path": "apple/Filters/MetalCI/*.iphoneos.metallib", "rule": "copy" },
                                { "path": "apple/Filters/MetalCI/Shader.metal", "type": "process" }
                            ]
                        },
                        {
                            "type": "swift",
                            "name": "NoResources"
                        }
                    ]
                }]
            }"#,
        )
        .unwrap();
        let targets = &cfg.products[0].targets;
        assert_eq!(targets[0].resources.len(), 2);
        assert_eq!(
            targets[0].resources[0].path,
            "apple/Filters/MetalCI/*.iphoneos.metallib"
        );
        assert_eq!(targets[0].resources[0].rule.as_deref(), Some("copy"));
        assert_eq!(targets[0].resources[1].rule.as_deref(), Some("process"));
        assert_eq!(targets[1].resources.len(), 0);
    }

    #[test]
    fn parses_nested_spm_versions_package_name_patches_and_variants() {
        let cfg: SpmConfig = serde_json::from_str(
            r#"{
                "products": [{
                    "name": "ExpoImage",
                    "spmPackages": [
                        {
                            "url": "https://github.com/SDWebImage/libavif-Xcode.git",
                            "productName": "libavif",
                            "version": { "exact": "1.0.0" },
                            "manifestPatches": [
                                { "find": "libaom", "replace": "libdav1d" }
                            ],
                            "variants": [{
                                "name": "core",
                                "when": { "podfileProperty": "expo-image.disable-libdav1d", "equals": "true" },
                                "manifestPatches": [
                                    { "find": "dependencies: [\"libaom\"]", "replace": "dependencies: []" }
                                ]
                            }]
                        },
                        {
                            "url": "https://github.com/zxingify/zxingify-objc.git",
                            "productName": "ZXingObjC",
                            "packageName": "CustomZXing",
                            "version": { "revision": "510db5f6ed293bf2f9e1905d3b8268c502f3fb55" }
                        },
                        {
                            "url": "https://github.com/example/ranged.git",
                            "productName": "Ranged",
                            "version": { "from": "2.0.0" }
                        },
                        {
                            "url": "https://github.com/example/branched.git",
                            "productName": "Branched",
                            "version": { "branch": "develop" }
                        }
                    ]
                }]
            }"#,
        )
        .unwrap();
        let deps = &cfg.products[0].spm_packages;
        assert_eq!(deps[0].effective_exact(), Some("1.0.0"));
        assert_eq!(deps[1].package_name.as_deref(), Some("CustomZXing"));
        assert_eq!(
            deps[1].effective_revision(),
            Some("510db5f6ed293bf2f9e1905d3b8268c502f3fb55")
        );
        assert_eq!(deps[2].effective_from(), Some("2.0.0"));
        assert_eq!(deps[3].effective_branch(), Some("develop"));

        let empty = BTreeMap::new();
        let (var_none, def_patches) = deps[0].active_manifest_patches(&empty).unwrap();
        assert_eq!(var_none, None);
        assert_eq!(def_patches.len(), 1);
        assert_eq!(def_patches[0].replace, "libdav1d");

        let with_core =
            BTreeMap::from([("expo-image.disable-libdav1d".to_owned(), "true".to_owned())]);
        let (var_core, core_patches) = deps[0].active_manifest_patches(&with_core).unwrap();
        assert_eq!(var_core, Some("core"));
        assert_eq!(core_patches[0].replace, "dependencies: []");

        let ok =
            apply_spm_manifest_patches("deps: [\"libaom\"]", def_patches, "libavif-Xcode").unwrap();
        assert_eq!(ok, "deps: [\"libdav1d\"]");
        let missing =
            apply_spm_manifest_patches("unchanged", def_patches, "libavif-Xcode").unwrap_err();
        assert_eq!(missing.code(), ErrorCode::InvalidManifest);
    }

    #[test]
    fn reads_package_swift_layouts_and_product_metadata() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("Package.swift"),
            r#"// swift-tools-version: 6.2
import PackageDescription

/* block comment mentioning .target(name: "Ignored", path: "nope") */
let package = Package(
  name: "expo-demo",
  targets: [
    // line comment .target(name: "AlsoIgnored")
    .target(
      name: "ExpoDemo_cpp",
      path: "common/cpp",
      sources: ["fabric", "Extra.cpp"],
      exclude: ["Deprecated/**"],
      publicHeadersPath: "include",
      cSettings: [.define("NDEBUG"), .define("FOO", to: "1")]
    ),
    .target(
      name: "ExpoDemo",
      dependencies: ["ExpoDemo_cpp", .product(name: "CoreHeaders", package: "CoreHeaders")],
      path: "ios/ExpoDemo",
      resources: [.copy("../PrivacyInfo.xcprivacy"), .process("Assets.xcassets")]
    ),
    .testTarget(
      name: "ExpoDemoTests",
      path: "ios/Tests"
    )
  ]
)
"#,
        )
        .unwrap();
        let layouts = read_package_swift_layouts(dir.path()).unwrap();
        assert_eq!(layouts.len(), 2);
        assert!(!layouts.contains_key("ExpoDemoTests"));
        assert!(!layouts.contains_key("Ignored"));
        let cpp = &layouts["ExpoDemo_cpp"];
        assert_eq!(cpp.path.as_deref(), Some("common/cpp"));
        assert_eq!(cpp.sources, vec!["fabric", "Extra.cpp"]);
        assert_eq!(cpp.exclude, vec!["Deprecated/**"]);
        assert_eq!(cpp.public_headers_path.as_deref(), Some("include"));
        assert_eq!(cpp.c_defines, vec!["-DNDEBUG", "-DFOO=1"]);

        let swift = &layouts["ExpoDemo"];
        assert_eq!(swift.local_dependencies, vec!["ExpoDemo_cpp"]);
        assert_eq!(swift.resources.len(), 2);
        assert_eq!(swift.resources[0].path, "../PrivacyInfo.xcprivacy");
        assert_eq!(swift.resources[0].rule.as_deref(), Some("copy"));
        assert_eq!(swift.resources[1].path, "Assets.xcassets");
        assert_eq!(swift.resources[1].rule.as_deref(), Some("process"));

        let cfg: SpmConfig = serde_json::from_str(
            r#"{
                "products": [{
                    "name": "ExpoDemo",
                    "swiftLanguageVersions": ["6.0"],
                    "excludeFromUmbrella": ["EXAdapter.h", "EXHolder.h"]
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.products[0].swift_language_versions, vec!["6.0"]);
        assert_eq!(
            cfg.products[0].exclude_from_umbrella,
            vec!["EXAdapter.h", "EXHolder.h"]
        );
    }

    #[test]
    fn deserializes_framework_target_and_rewrites_local_package_deps() {
        let target: SpmTarget = serde_json::from_str(
            r#"{
                "type": "framework",
                "name": "libskia",
                "package": "react-native-skia-apple-ios",
                "path": "libs/libskia.xcframework"
            }"#,
        )
        .unwrap();
        assert_eq!(target.kind, "framework");
        assert_eq!(target.name, "libskia");
        assert_eq!(
            target.package.as_deref(),
            Some("react-native-skia-apple-ios")
        );
        assert_eq!(target.path.as_deref(), Some("libs/libskia.xcframework"));

        let manifest = r#"
let package = Package(
  name: "libavif",
  dependencies: [
    // .package(url: "https://github.com/SDWebImage/libdav1d-Xcode.git", from: "1.2.0")
    .package(url: "https://github.com/SDWebImage/libdav1d-Xcode.git", from: "1.2.0"),
    .package(url: "https://github.com/example/other-dep.git", exact: "2.0.0")
  ]
)
"#;
        let overrides =
            BTreeMap::from([("libdav1d-xcode".to_owned(), "../libdav1d-Xcode".to_owned())]);
        let rewritten = rewrite_patched_manifest_local_deps(manifest, &overrides);
        assert!(rewritten.contains(
            r#"// .package(url: "https://github.com/SDWebImage/libdav1d-Xcode.git", from: "1.2.0")"#
        ));
        assert!(rewritten.contains(r#".package(path: "../libdav1d-Xcode"),"#));
        assert!(rewritten.contains(
            r#".package(url: "https://github.com/example/other-dep.git", exact: "2.0.0")"#
        ));
    }
}
