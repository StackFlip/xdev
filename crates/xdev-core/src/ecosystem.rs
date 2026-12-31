//! Multi-framework Linux iOS project inspection, manifest parsers, and build planners (Stage 5.1).
//!
//! Covers Apple `SwiftBuild` (`.xcodeproj` / `.xcworkspace` and `xcodebuild` stand-in), `Flutter`,
//! `Kotlin` Multiplatform (`KMP`), `Rust` (`Tauri` / `Dioxus` / `Bevy` / generic Cargo), `.NET` for
//! `iOS` (`NativeAOT`), `CocoaPods`, `Carthage`, `Fastlane`, and `Bazel` `rules_apple` refusal
//! diagnostics using bounded pure-Rust parsing with zero process-global reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::error::{ErrorCode, XdevError};
use crate::model::BuildConfiguration;
use crate::pbxproj::{PbxProjectMetadata, read_pbxproj};

/// Maximum file size accepted when reading ecosystem manifests (`1 MiB`).
pub const ECOSYSTEM_MANIFEST_BYTES_MAX: u64 = 1024 * 1024;

/// Maximum `<FileRef>` entries parsed from a single `contents.xcworkspacedata`.
pub const WORKSPACE_REFS_MAX: usize = 512;

/// Maximum `<Group>` nesting depth permitted in `contents.xcworkspacedata`.
const WORKSPACE_GROUP_DEPTH_MAX: usize = 64;

/// Maximum lines scanned in line-based parsers (`pubspec.yaml`, `Podfile`, `Cartfile`, `Fastfile`).
const MANIFEST_LINES_MAX: usize = 16_384;

/// Maximum CLI arguments parsed by `xdev xcodebuild`.
pub const XCODEBUILD_ARGS_MAX: usize = 256;

/// Maximum directory entries inspected at top-level project scans.
const PROJECT_SCAN_ENTRIES_MAX: usize = 256;

/// Recognized `Rust` iOS application framework flavor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RustIosFramework {
    /// `Tauri` mobile application (`src-tauri/tauri.conf.json` or `tauri` dependency).
    Tauri,
    /// `Dioxus` mobile application (`Dioxus.toml` or `dioxus` dependency).
    Dioxus,
    /// `Bevy` application (`bevy` dependency).
    Bevy,
    /// Generic `Cargo` crate declaring `[package.metadata.ios]` or iOS target metadata.
    GenericCargo,
}

/// Target Apple architecture and SDK slice for multi-framework iOS builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EcosystemIosTarget {
    /// Physical iOS device (`arm64-apple-ios`).
    DeviceArm64,
    /// `x86_64` iOS Simulator (`x86_64-apple-ios-simulator`).
    SimulatorX86_64,
    /// `arm64` iOS Simulator (`arm64-apple-ios-simulator`).
    SimulatorArm64,
}

impl EcosystemIosTarget {
    /// Returns `true` when targeting an iOS Simulator slice.
    #[must_use]
    pub const fn is_simulator(self) -> bool {
        !matches!(self, Self::DeviceArm64)
    }

    /// Returns the Mach-O / Xcode architecture (`arm64` or `x86_64`).
    #[must_use]
    pub const fn arch(self) -> &'static str {
        match self {
            Self::DeviceArm64 | Self::SimulatorArm64 => "arm64",
            Self::SimulatorX86_64 => "x86_64",
        }
    }

    /// Returns the Apple SDK family (`iphoneos` or `iphonesimulator`).
    #[must_use]
    pub const fn sdk_name(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "iphoneos",
            Self::SimulatorX86_64 | Self::SimulatorArm64 => "iphonesimulator",
        }
    }

    /// Returns the canonical LLVM/Swift target triple.
    #[must_use]
    pub const fn triple(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "arm64-apple-ios",
            Self::SimulatorX86_64 => "x86_64-apple-ios-simulator",
            Self::SimulatorArm64 => "arm64-apple-ios-simulator",
        }
    }

    /// Returns the Rust Cargo target triple.
    #[must_use]
    pub const fn rust_triple(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "aarch64-apple-ios",
            Self::SimulatorX86_64 => "x86_64-apple-ios",
            Self::SimulatorArm64 => "aarch64-apple-ios-sim",
        }
    }

    /// Returns the `.NET` runtime identifier (`RID`).
    #[must_use]
    pub const fn dotnet_rid(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "ios-arm64",
            Self::SimulatorX86_64 => "iossimulator-x64",
            Self::SimulatorArm64 => "iossimulator-arm64",
        }
    }
}

/// Multi-framework and auxiliary ecosystem tool indicators discovered in a project directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct EcosystemTools {
    /// Whether `Podfile` or `ios/Podfile` is present.
    pub has_cocoapods: bool,
    /// Whether `Cartfile` or `Cartfile.resolved` is present.
    pub has_carthage: bool,
    /// Whether `fastlane/Fastfile`, `Fastfile`, or `ios/fastlane/Fastfile` is present.
    pub has_fastlane: bool,
    /// Relative `.xcodeproj` directories discovered in root, `ios/`, or `iosApp/`.
    pub xcodeproj_paths: Vec<PathBuf>,
    /// Relative `.xcworkspace` directories discovered in root, `ios/`, or `iosApp/`.
    pub xcworkspace_paths: Vec<PathBuf>,
    /// Relative `Tuist` manifest path (`Workspace.swift` or `Project.swift`), if present.
    pub tuist_manifest: Option<PathBuf>,
    /// Relative `XcodeGen` specification path (`project.yml`, `project.yaml`, or `project-*.yml`), if present.
    pub xcodegen_spec: Option<PathBuf>,
    /// Detected `Rust` iOS framework flavor, if any.
    pub rust_framework: Option<RustIosFramework>,
    /// Relative `.csproj` file path declaring a `net*-ios` target framework.
    pub dotnet_csproj: Option<PathBuf>,
    /// Relative `pubspec.yaml` path when `Flutter` SDK dependencies are declared.
    pub flutter_pubspec: Option<PathBuf>,
    /// Relative `Gradle` build script path when `KMP` iOS targets are declared.
    pub kmp_gradle: Option<PathBuf>,
}

impl EcosystemTools {
    /// Returns `true` when no Stage 5.1 framework or auxiliary ecosystem tool was detected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.has_cocoapods
            && !self.has_carthage
            && !self.has_fastlane
            && self.tuist_manifest.is_none()
            && self.xcodegen_spec.is_none()
            && self.xcodeproj_paths.is_empty()
            && self.xcworkspace_paths.is_empty()
            && self.rust_framework.is_none()
            && self.dotnet_csproj.is_none()
            && self.flutter_pubspec.is_none()
            && self.kmp_gradle.is_none()
    }
}

/// Reads a UTF-8 manifest file bounded strictly by `max_bytes`.
///
/// # Errors
///
/// Returns [`XdevError`] when opening, sizing, reading, or UTF-8 decoding fails, or when size
/// exceeds `max_bytes`.
pub fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, XdevError> {
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let meta = file.metadata().map_err(|err| XdevError::io(path, &err))?;
    if meta.len() > max_bytes {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "manifest exceeds {max_bytes} bytes ({} bytes): {}",
                meta.len(),
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| XdevError::io(path, &err))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "manifest exceeded {max_bytes} bytes while reading: {}",
                path.display()
            ),
        ));
    }
    String::from_utf8(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("manifest is not valid UTF-8 ({}): {err}", path.display()),
        )
    })
}

/// Inspects `project_dir` for Xcode, `Flutter`, `KMP`, `Rust`, `.NET`, `CocoaPods`, `Carthage`,
/// and `Fastlane` artifacts without mutating disk or reading ambient environment state.
///
/// # Errors
///
/// Returns [`XdevError`] when a recognized manifest file exceeds size limits or fails validation.
pub fn inspect_ecosystem_tools(project_dir: &Path) -> Result<EcosystemTools, XdevError> {
    let mut tools = EcosystemTools {
        has_cocoapods: project_dir.join("Podfile").is_file()
            || project_dir.join("ios/Podfile").is_file()
            || project_dir.join("ios/App/Podfile").is_file(),
        has_carthage: project_dir.join("Cartfile").is_file()
            || project_dir.join("Cartfile.resolved").is_file(),
        has_fastlane: project_dir.join("fastlane/Fastfile").is_file()
            || project_dir.join("Fastfile").is_file()
            || project_dir.join("ios/fastlane/Fastfile").is_file(),
        ..EcosystemTools::default()
    };

    collect_xcode_containers(project_dir, &mut tools)?;
    tools.flutter_pubspec = detect_flutter_pubspec(project_dir)?;
    tools.kmp_gradle = detect_kmp_gradle_path(project_dir)?;
    tools.dotnet_csproj = detect_dotnet_ios_csproj(project_dir)?;
    tools.rust_framework = detect_rust_ios_framework(project_dir)?;
    Ok(tools)
}

fn collect_xcode_containers(
    project_dir: &Path,
    tools: &mut EcosystemTools,
) -> Result<(), XdevError> {
    let mut tuist_candidates = Vec::new();
    let mut xcodegen_candidates = Vec::new();
    let subdirs = [
        PathBuf::from("."),
        PathBuf::from("ios"),
        PathBuf::from("iosApp"),
    ];
    for rel_dir in subdirs {
        collect_containers_in_dir(
            project_dir,
            &rel_dir,
            tools,
            &mut tuist_candidates,
            &mut xcodegen_candidates,
        )?;
        if rel_dir != Path::new(".") {
            collect_nested_xcodeproj_dirs(
                project_dir,
                &rel_dir,
                tools,
                &mut tuist_candidates,
                &mut xcodegen_candidates,
            )?;
        }
    }
    collect_workspace_member_projects(project_dir, tools);
    tools.xcodeproj_paths.sort();
    tools.xcodeproj_paths.dedup();
    tools.xcworkspace_paths.sort();
    tools.xcworkspace_paths.dedup();
    tools.tuist_manifest = pick_preferred_tuist_manifest(&mut tuist_candidates);
    tools.xcodegen_spec = pick_preferred_xcodegen_spec(&mut xcodegen_candidates);
    Ok(())
}

fn collect_containers_in_dir(
    project_dir: &Path,
    rel_dir: &Path,
    tools: &mut EcosystemTools,
    tuist_candidates: &mut Vec<PathBuf>,
    xcodegen_candidates: &mut Vec<PathBuf>,
) -> Result<(), XdevError> {
    let abs_dir = if rel_dir == Path::new(".") {
        project_dir.to_path_buf()
    } else {
        project_dir.join(rel_dir)
    };
    if !abs_dir.is_dir() {
        return Ok(());
    }
    let check_generators = rel_dir != Path::new("iosApp");
    let entries = fs::read_dir(&abs_dir).map_err(|err| XdevError::io(&abs_dir, &err))?;
    for entry_res in entries.take(PROJECT_SCAN_ENTRIES_MAX) {
        let entry = entry_res.map_err(|err| XdevError::io(&abs_dir, &err))?;
        let path = entry.path();
        let rel_path = if rel_dir == Path::new(".") {
            PathBuf::from(entry.file_name())
        } else {
            rel_dir.join(entry.file_name())
        };
        if path.is_dir() {
            match path.extension().and_then(|ext| ext.to_str()) {
                Some("xcodeproj") if !is_ignored_pods_xcodeproj(&rel_path) => {
                    tools.xcodeproj_paths.push(rel_path);
                }
                Some("xcworkspace") => tools.xcworkspace_paths.push(rel_path),
                _ => {}
            }
            continue;
        }
        if check_generators
            && path.is_file()
            && let Some(name) = entry.file_name().to_str()
        {
            if is_tuist_manifest_name(name) {
                tuist_candidates.push(rel_path);
            } else if is_xcodegen_spec_name(name) {
                xcodegen_candidates.push(rel_path);
            }
        }
    }
    Ok(())
}

fn collect_nested_xcodeproj_dirs(
    project_dir: &Path,
    rel_dir: &Path,
    tools: &mut EcosystemTools,
    tuist_candidates: &mut Vec<PathBuf>,
    xcodegen_candidates: &mut Vec<PathBuf>,
) -> Result<(), XdevError> {
    let abs_dir = project_dir.join(rel_dir);
    if !abs_dir.is_dir() {
        return Ok(());
    }
    let entries = fs::read_dir(&abs_dir).map_err(|err| XdevError::io(&abs_dir, &err))?;
    for entry_res in entries.take(PROJECT_SCAN_ENTRIES_MAX) {
        let entry = entry_res.map_err(|err| XdevError::io(&abs_dir, &err))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "Pods" | "Carthage" | "build" | "DerivedData"
            )
            || matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("xcodeproj" | "xcworkspace")
            )
        {
            continue;
        }
        let child_rel = rel_dir.join(name);
        collect_containers_in_dir(
            project_dir,
            &child_rel,
            tools,
            tuist_candidates,
            xcodegen_candidates,
        )?;
    }
    Ok(())
}

fn collect_workspace_member_projects(project_dir: &Path, tools: &mut EcosystemTools) {
    for ws_rel in &tools.xcworkspace_paths {
        let abs_ws = project_dir.join(ws_rel);
        let Ok(manifest) = read_xcworkspace(&abs_ws) else {
            continue;
        };
        for member_abs in manifest.project_paths {
            if is_ignored_pods_xcodeproj(&member_abs)
                || !member_abs.join("project.pbxproj").is_file()
            {
                continue;
            }
            if let Ok(rel) = member_abs.strip_prefix(project_dir) {
                tools.xcodeproj_paths.push(rel.to_path_buf());
            }
        }
    }
}

fn is_ignored_pods_xcodeproj(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "Pods")
        || path
            .file_name()
            .is_some_and(|name| name == "Pods.xcodeproj")
}

fn pick_preferred_tuist_manifest(candidates: &mut [PathBuf]) -> Option<PathBuf> {
    for preferred in [
        "Workspace.swift",
        "Project.swift",
        "ios/Workspace.swift",
        "ios/Project.swift",
    ] {
        let target = Path::new(preferred);
        if let Some(found) = candidates.iter().find(|p| p.as_path() == target) {
            return Some(found.clone());
        }
    }
    candidates.sort();
    candidates.first().cloned()
}

fn pick_preferred_xcodegen_spec(candidates: &mut [PathBuf]) -> Option<PathBuf> {
    for preferred in [
        "project.yml",
        "project.yaml",
        "ios/project.yml",
        "ios/project.yaml",
    ] {
        let target = Path::new(preferred);
        if let Some(found) = candidates.iter().find(|p| p.as_path() == target) {
            return Some(found.clone());
        }
    }
    candidates.sort();
    candidates.first().cloned()
}

fn is_tuist_manifest_name(name: &str) -> bool {
    matches!(name, "Project.swift" | "Workspace.swift")
}

fn is_xcodegen_spec_name(name: &str) -> bool {
    name == "project.yml"
        || name == "project.yaml"
        || (name.starts_with("project-")
            && Path::new(name).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml")
            }))
}

fn detect_flutter_pubspec(project_dir: &Path) -> Result<Option<PathBuf>, XdevError> {
    let path = project_dir.join("pubspec.yaml");
    if !path.is_file() {
        return Ok(None);
    }
    let parsed = read_flutter_pubspec(&path)?;
    if parsed.has_flutter_sdk {
        Ok(Some(PathBuf::from("pubspec.yaml")))
    } else {
        Ok(None)
    }
}

fn detect_kmp_gradle_path(project_dir: &Path) -> Result<Option<PathBuf>, XdevError> {
    Ok(detect_kmp_gradle_candidate(project_dir)?.map(|c| c.rel_path))
}

struct KmpGradleCandidate {
    rel_path: PathBuf,
    inherited_kmp: bool,
    inherited_ios_targets: Vec<String>,
    inherited_compose: bool,
    score: u8,
}

#[derive(Default)]
struct KmpConventionCatalog {
    ios_plugin_ids: BTreeSet<String>,
    compose_plugin_ids: BTreeSet<String>,
    ios_targets: Vec<String>,
}

fn detect_kmp_gradle_candidate(
    project_dir: &Path,
) -> Result<Option<KmpGradleCandidate>, XdevError> {
    let mut candidates = discover_gradle_candidates(project_dir)?;
    candidates.sort();
    candidates.dedup();
    let catalog = discover_kmp_convention_catalog(project_dir)?;
    let aliases = read_gradle_version_catalog_plugins(project_dir)?;

    let mut best: Option<KmpGradleCandidate> = None;
    for rel in candidates {
        let abs = project_dir.join(&rel);
        if !abs.is_file() {
            continue;
        }
        let text = read_bounded_utf8(&abs, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
        if let Some(cand) = score_kmp_gradle_candidate(&rel, &text, &catalog, &aliases) {
            let replace = best.as_ref().is_none_or(|cur| cand.score > cur.score);
            if replace {
                best = Some(cand);
            }
        }
    }
    Ok(best)
}

fn is_external_kmp_plugin_id(plugin_id: &str) -> bool {
    let lower = plugin_id.to_ascii_lowercase();
    if lower.contains("android") {
        return false;
    }
    let last_seg_matches = plugin_id.rsplit('.').next().is_some_and(|seg| {
        seg.eq_ignore_ascii_case("multiplatform") || seg.eq_ignore_ascii_case("kmp")
    });
    lower == "org.jetbrains.kotlin.multiplatform" || last_seg_matches || lower.contains(".kmp.")
}

fn has_ios_framework_signal(text: &str) -> bool {
    has_ios_target_declaration(text)
        || text.contains("addIosTargets")
        || text.contains("XCFramework")
        || text.contains("KotlinNativeTarget")
        || text.contains("iosMain")
        || text.contains("iosTest")
}

fn score_kmp_gradle_candidate(
    rel: &Path,
    text: &str,
    catalog: &KmpConventionCatalog,
    aliases: &BTreeMap<String, String>,
) -> Option<KmpGradleCandidate> {
    let is_root = rel == Path::new("build.gradle.kts") || rel == Path::new("build.gradle");
    let has_framework = text.contains("binaries.framework")
        || text.contains("KotlinNativeTarget")
        || text.contains("baseName")
        || text.contains("frameworkName")
        || text.contains("addIosTargets")
        || text.contains("XCFramework");
    let rel_str = rel.to_string_lossy();
    let preferred_dir = u8::from(
        rel_str.contains("shared")
            || rel_str.contains("composeApp")
            || rel_str.contains("common")
            || rel_str.contains("ios-framework")
            || rel_str.contains("iosFramework"),
    );

    if has_kmp_ios_declarations_with_aliases(text, aliases) {
        let score = 10 + u8::from(has_framework) * 5 + u8::from(!is_root) * 2 + preferred_dir;
        return Some(KmpGradleCandidate {
            rel_path: rel.to_path_buf(),
            inherited_kmp: false,
            inherited_ios_targets: Vec::new(),
            inherited_compose: false,
            score,
        });
    }

    let applied = extract_applied_gradle_plugins(text, aliases);
    let uses_kmp_conv = applied.iter().any(|p| catalog.ios_plugin_ids.contains(p));
    let uses_external_kmp =
        applied.iter().any(|p| is_external_kmp_plugin_id(p)) && has_ios_framework_signal(text);
    if !uses_kmp_conv && !uses_external_kmp {
        return None;
    }
    let inherited_compose = applied
        .iter()
        .any(|p| catalog.compose_plugin_ids.contains(p));
    let base = if uses_kmp_conv { 5 } else { 8 };
    let score = base + u8::from(has_framework) * 5 + u8::from(!is_root) * 2 + preferred_dir;
    Some(KmpGradleCandidate {
        rel_path: rel.to_path_buf(),
        inherited_kmp: true,
        inherited_ios_targets: catalog.ios_targets.clone(),
        inherited_compose,
        score,
    })
}

fn discover_gradle_candidates(project_dir: &Path) -> Result<Vec<PathBuf>, XdevError> {
    let mut candidates = Vec::new();
    for root_file in ["build.gradle.kts", "build.gradle"] {
        if project_dir.join(root_file).is_file() {
            candidates.push(PathBuf::from(root_file));
        }
    }
    for sub in ["shared", "composeApp", "app", "kmp", "common"] {
        for name in ["build.gradle.kts", "build.gradle"] {
            let rel = Path::new(sub).join(name);
            if project_dir.join(&rel).is_file() {
                candidates.push(rel);
            }
        }
    }
    for settings_name in ["settings.gradle.kts", "settings.gradle"] {
        let settings_path = project_dir.join(settings_name);
        if settings_path.is_file() {
            append_settings_gradle_candidates(project_dir, &settings_path, &mut candidates)?;
        }
    }
    Ok(candidates)
}

fn append_settings_gradle_candidates(
    project_dir: &Path,
    settings_path: &Path,
    candidates: &mut Vec<PathBuf>,
) -> Result<(), XdevError> {
    let text = read_bounded_utf8(settings_path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    for module_rel in parse_settings_gradle_modules(&text) {
        for build_name in ["build.gradle.kts", "build.gradle"] {
            let rel = module_rel.join(build_name);
            if project_dir.join(&rel).is_file() {
                candidates.push(rel);
            }
        }
    }
    Ok(())
}

fn parse_settings_gradle_modules(text: &str) -> Vec<PathBuf> {
    let mut modules = Vec::new();
    let mut in_include_block = false;
    let mut in_block_comment = false;
    for line in text.lines().take(MANIFEST_LINES_MAX) {
        let clean = strip_kotlin_comments(line, &mut in_block_comment);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        let starts_include = is_gradle_include_stmt(trimmed);
        if !in_include_block && !starts_include {
            continue;
        }
        for quoted in extract_quoted_tokens(trimmed) {
            let clean_mod = quoted.trim_start_matches(':').replace(':', "/");
            if !clean_mod.is_empty()
                && !clean_mod.contains("..")
                && !clean_mod.starts_with('/')
                && !clean_mod.contains('*')
            {
                modules.push(PathBuf::from(clean_mod));
            }
        }
        in_include_block = starts_include && trimmed.contains('(') && !trimmed.contains(')')
            || (in_include_block && !trimmed.contains(')'));
    }
    modules
}

fn is_gradle_include_stmt(trimmed: &str) -> bool {
    for kw in ["include", "includeFlat"] {
        if let Some(rest) = trimmed.strip_prefix(kw)
            && (rest.is_empty() || rest.starts_with('(') || rest.starts_with(char::is_whitespace))
        {
            return true;
        }
    }
    false
}

fn strip_kotlin_comments(line: &str, in_block: &mut bool) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut idx = 0usize;
    while idx < chars.len() {
        let cur = chars.get(idx).copied();
        let next = chars.get(idx + 1).copied();
        if *in_block {
            if cur == Some('*') && next == Some('/') {
                *in_block = false;
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }
        if cur == Some('/') && next == Some('*') {
            *in_block = true;
            idx += 2;
            continue;
        }
        if cur == Some('/') && next == Some('/') {
            break;
        }
        if let Some(ch) = cur {
            out.push(ch);
        }
        idx += 1;
    }
    out
}

fn discover_kmp_convention_catalog(project_dir: &Path) -> Result<KmpConventionCatalog, XdevError> {
    let mut dirs = vec![
        project_dir.join("buildSrc"),
        project_dir.join("build-logic"),
        project_dir.join("gradle/build-logic"),
        project_dir.join("app-gradle-plugins"),
    ];
    for settings_name in ["settings.gradle.kts", "settings.gradle"] {
        let settings_path = project_dir.join(settings_name);
        if settings_path.is_file() {
            let text = read_bounded_utf8(&settings_path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
            for rel in parse_settings_include_builds(&text) {
                dirs.push(project_dir.join(rel));
            }
        }
    }
    let mut catalog = KmpConventionCatalog::default();
    let mut seen_dirs = BTreeSet::new();
    for dir in dirs {
        if dir.is_dir() && seen_dirs.insert(dir.clone()) {
            scan_convention_dir(&dir, &mut catalog);
        }
    }
    Ok(catalog)
}

fn parse_settings_include_builds(text: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines().take(MANIFEST_LINES_MAX) {
        let clean = strip_kotlin_comments(line, &mut in_block);
        let trimmed = clean.trim();
        if trimmed.starts_with("includeBuild") {
            for tok in extract_quoted_tokens(trimmed) {
                if !tok.is_empty() && !tok.contains("..") && !tok.starts_with('/') {
                    out.push(PathBuf::from(tok));
                }
            }
        }
    }
    out
}

fn scan_convention_dir(dir: &Path, catalog: &mut KmpConventionCatalog) {
    let files = collect_bounded_files(dir, &["kt", "kts"], &["build", ".gradle", ".git"], 12, 256);
    let mut class_to_id: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut kmp_files: Vec<(PathBuf, String)> = Vec::new();
    let mut compose_files: Vec<(PathBuf, String)> = Vec::new();

    for file in files {
        let Ok(text) = read_bounded_utf8(&file, ECOSYSTEM_MANIFEST_BYTES_MAX) else {
            continue;
        };
        if file
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "build.gradle.kts" || n == "build.gradle")
        {
            collect_registered_gradle_plugins(&text, &mut class_to_id);
        }
        if has_kmp_ios_declarations(&text) {
            kmp_files.push((file.clone(), text.clone()));
            for target in ["iosArm64", "iosSimulatorArm64", "iosX64"] {
                if text.contains(target) && !catalog.ios_targets.iter().any(|t| t == target) {
                    catalog.ios_targets.push(target.to_owned());
                }
            }
        }
        if has_compose_declarations(&text) {
            compose_files.push((file, text));
        }
    }

    register_matching_convention_ids(&kmp_files, &class_to_id, &mut catalog.ios_plugin_ids);
    register_matching_convention_ids(
        &compose_files,
        &class_to_id,
        &mut catalog.compose_plugin_ids,
    );
}

fn collect_registered_gradle_plugins(text: &str, class_to_id: &mut BTreeMap<String, Vec<String>>) {
    let mut pending_id: Option<String> = None;
    for line in text.lines().take(MANIFEST_LINES_MAX) {
        let trimmed = line.trim();
        if trimmed.contains("id")
            && trimmed.contains('=')
            && let Some(id_val) = extract_quoted_tokens(trimmed).into_iter().next()
        {
            pending_id = Some(id_val);
        } else if trimmed.contains("implementationClass")
            && let Some(cls) = extract_quoted_tokens(trimmed).into_iter().next()
            && let Some(id_val) = pending_id.take()
        {
            let short = cls.rsplit('.').next().unwrap_or(&cls).to_owned();
            class_to_id.entry(short).or_default().push(id_val);
        } else if trimmed.starts_with('}') {
            pending_id = None;
        }
    }
}

fn register_matching_convention_ids(
    files: &[(PathBuf, String)],
    class_to_id: &BTreeMap<String, Vec<String>>,
    out_ids: &mut BTreeSet<String>,
) {
    for (path, text) in files {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(stem) = name.strip_suffix(".gradle.kts")
            && stem != "build"
            && stem != "settings"
        {
            out_ids.insert(stem.to_owned());
            continue;
        }
        if let Some(stem) = name.strip_suffix(".kt") {
            if let Some(ids) = class_to_id.get(stem) {
                out_ids.extend(ids.iter().cloned());
            }
            for (cls_name, ids) in class_to_id {
                if text.contains(&format!("class {cls_name}")) {
                    out_ids.extend(ids.iter().cloned());
                }
            }
        }
    }
}

fn read_gradle_version_catalog_plugins(
    project_dir: &Path,
) -> Result<BTreeMap<String, String>, XdevError> {
    let mut map = BTreeMap::new();
    let toml_path = project_dir.join("gradle/libs.versions.toml");
    if !toml_path.is_file() {
        return Ok(map);
    }
    let text = read_bounded_utf8(&toml_path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let mut in_plugins = false;
    for line in text.lines().take(MANIFEST_LINES_MAX) {
        let clean = strip_toml_comment(line).trim();
        if clean.starts_with('[') && clean.ends_with(']') {
            in_plugins = clean == "[plugins]";
            continue;
        }
        if !in_plugins {
            continue;
        }
        if let Some((alias_raw, val)) = clean.split_once('=')
            && let Some(plugin_id) = extract_toml_plugin_id(val)
        {
            let normalized = alias_raw.trim().replace(['-', '_'], ".");
            map.insert(normalized, plugin_id);
        }
    }
    Ok(map)
}

fn extract_toml_plugin_id(val: &str) -> Option<String> {
    if let Some(pos) = val.find("id")
        && let Some(after) = val.get(pos + 2..)
        && after.trim_start().starts_with('=')
    {
        return extract_quoted_tokens(after).into_iter().next();
    }
    let trimmed = val.trim();
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        let tok = extract_quoted_tokens(trimmed).into_iter().next()?;
        return tok.split(':').next().map(str::to_owned);
    }
    None
}

fn extract_applied_gradle_plugins(
    text: &str,
    aliases: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let mut plugins = BTreeSet::new();
    let mut in_block = false;
    for line in text.lines().take(MANIFEST_LINES_MAX) {
        let clean = strip_kotlin_comments(line, &mut in_block);
        let trimmed = clean.trim();
        if trimmed.contains("apply false") {
            continue;
        }
        if trimmed.contains("id(") || trimmed.contains("id ") {
            for tok in extract_quoted_tokens(trimmed) {
                if !tok.is_empty() {
                    plugins.insert(tok);
                }
            }
        }
        if let Some(pos) = trimmed.find("libs.plugins.")
            && let Some(after) = trimmed.get(pos + "libs.plugins.".len()..)
        {
            let key: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
                .collect();
            let norm = key.replace(['-', '_'], ".");
            if let Some(resolved) = aliases.get(&norm) {
                plugins.insert(resolved.clone());
            } else if !norm.is_empty() {
                plugins.insert(norm);
            }
        }
    }
    plugins
}

fn collect_bounded_files(
    root: &Path,
    exts: &[&str],
    skip_dirs: &[&str],
    max_depth: usize,
    max_files: usize,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for path in children {
            if out.len() >= max_files {
                return out;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if path.is_dir() {
                if depth < max_depth && !skip_dirs.contains(&name) {
                    stack.push((path, depth + 1));
                }
            } else if path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| exts.iter().any(|want| e.eq_ignore_ascii_case(want)))
            {
                out.push(path);
            }
        }
    }
    out
}

fn detect_dotnet_ios_csproj(project_dir: &Path) -> Result<Option<PathBuf>, XdevError> {
    let abs_files = collect_bounded_files(
        project_dir,
        &["csproj"],
        &["bin", "obj", ".git", "node_modules", ".xdev", "build"],
        2,
        PROJECT_SCAN_ENTRIES_MAX,
    );
    let mut best: Option<(u8, PathBuf)> = None;
    for abs in abs_files {
        let rel = abs.strip_prefix(project_dir).unwrap_or(&abs).to_path_buf();
        let text = read_bounded_utf8(&abs, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
        let props = collect_msbuild_properties(&abs);
        if extract_dotnet_ios_tfm_resolved(&text, &abs, &props).is_none() {
            continue;
        }
        let score = score_dotnet_csproj(&text);
        if best
            .as_ref()
            .is_none_or(|(bs, br)| score > *bs || (score == *bs && rel < *br))
        {
            best = Some((score, rel));
        }
    }
    Ok(best.map(|(_, rel)| rel))
}

fn score_dotnet_csproj(xml_text: &str) -> u8 {
    let is_binding = extract_xml_element_text(xml_text, "IsBindingProject")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let is_exe = extract_xml_element_text(xml_text, "OutputType")
        .is_some_and(|v| v.eq_ignore_ascii_case("exe"));
    let is_maui = extract_xml_element_text(xml_text, "UseMaui")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if (is_exe || is_maui) && !is_binding {
        3
    } else if !is_binding {
        2
    } else {
        1
    }
}

struct ResolvedRustCrate {
    crate_dir: PathBuf,
    cargo_toml: PathBuf,
    tauri_conf: Option<PathBuf>,
    framework: RustIosFramework,
}

fn detect_rust_ios_framework(project_dir: &Path) -> Result<Option<RustIosFramework>, XdevError> {
    Ok(resolve_rust_ios_crate(project_dir)?.map(|c| c.framework))
}

pub(crate) fn resolve_rust_ios_crate_dir(project_dir: &Path) -> Option<PathBuf> {
    resolve_rust_ios_crate(project_dir)
        .ok()
        .flatten()
        .map(|c| c.crate_dir)
}

fn resolve_rust_ios_crate(project_dir: &Path) -> Result<Option<ResolvedRustCrate>, XdevError> {
    let src_tauri_dir = project_dir.join("src-tauri");
    let src_tauri_conf = src_tauri_dir.join("tauri.conf.json");
    let root_tauri_conf = project_dir.join("tauri.conf.json");
    let src_tauri_cargo = src_tauri_dir.join("Cargo.toml");
    let root_cargo = project_dir.join("Cargo.toml");

    if src_tauri_conf.is_file() || root_tauri_conf.is_file() {
        let conf_path = if src_tauri_conf.is_file() {
            src_tauri_conf
        } else {
            root_tauri_conf
        };
        let _ = read_bounded_utf8(&conf_path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
        let (crate_dir, cargo_toml) = if src_tauri_cargo.is_file() {
            let _ = read_bounded_utf8(&src_tauri_cargo, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
            (src_tauri_dir, src_tauri_cargo)
        } else {
            (project_dir.to_path_buf(), root_cargo)
        };
        return Ok(Some(ResolvedRustCrate {
            crate_dir,
            cargo_toml,
            tauri_conf: Some(conf_path),
            framework: RustIosFramework::Tauri,
        }));
    }

    if src_tauri_cargo.is_file()
        && let Some(framework) = classify_single_rust_crate(project_dir, &src_tauri_cargo, false)?
    {
        return Ok(Some(ResolvedRustCrate {
            crate_dir: src_tauri_dir,
            cargo_toml: src_tauri_cargo,
            tauri_conf: None,
            framework,
        }));
    }
    if !root_cargo.is_file() {
        return Ok(None);
    }
    let root_text = read_bounded_utf8(&root_cargo, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let has_dioxus_toml = project_dir.join("Dioxus.toml").is_file();
    if let Ok(meta) = parse_rust_ios_cargo_toml(&root_text, false, has_dioxus_toml)
        && is_rust_ios_crate(&meta, &root_text)
    {
        return Ok(Some(ResolvedRustCrate {
            crate_dir: project_dir.to_path_buf(),
            cargo_toml: root_cargo,
            tauri_conf: None,
            framework: meta.framework,
        }));
    }
    if root_text.contains("[workspace]") {
        return find_rust_workspace_ios_crate(project_dir, &root_text);
    }
    Ok(None)
}

fn classify_single_rust_crate(
    project_dir: &Path,
    cargo_path: &Path,
    has_tauri_conf: bool,
) -> Result<Option<RustIosFramework>, XdevError> {
    let text = read_bounded_utf8(cargo_path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let has_dioxus = project_dir.join("Dioxus.toml").is_file();
    if let Ok(meta) = parse_rust_ios_cargo_toml(&text, has_tauri_conf, has_dioxus)
        && is_rust_ios_crate(&meta, &text)
    {
        return Ok(Some(meta.framework));
    }
    Ok(None)
}

fn is_rust_ios_crate(meta: &RustIosCargoMetadata, text: &str) -> bool {
    meta.framework != RustIosFramework::GenericCargo
        || meta.has_ios_metadata
        || has_ios_target_section(text)
}

fn find_rust_workspace_ios_crate(
    project_dir: &Path,
    root_toml: &str,
) -> Result<Option<ResolvedRustCrate>, XdevError> {
    let (members, excludes) = parse_cargo_workspace_members(root_toml);
    let member_dirs = expand_cargo_workspace_dirs(project_dir, &members, &excludes);
    let mut best: Option<(u8, ResolvedRustCrate)> = None;

    for dir in member_dirs {
        let cargo = dir.join("Cargo.toml");
        if !cargo.is_file() {
            continue;
        }
        let text = read_bounded_utf8(&cargo, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
        let tauri_conf = dir
            .join("tauri.conf.json")
            .is_file()
            .then(|| dir.join("tauri.conf.json"));
        let has_dioxus = dir.join("Dioxus.toml").is_file();
        let Ok(meta) = parse_rust_ios_cargo_toml(&text, tauri_conf.is_some(), has_dioxus) else {
            continue;
        };
        if !is_rust_ios_crate(&meta, &text) {
            continue;
        }
        let is_app = text.contains("[[bin]]")
            || text.contains("[[example]]")
            || dir.join("src/main.rs").is_file();
        let score = if meta.framework != RustIosFramework::GenericCargo || meta.has_ios_metadata {
            3
        } else if is_app {
            2
        } else {
            1
        };
        if best.as_ref().is_none_or(|(bs, _)| score > *bs) {
            best = Some((
                score,
                ResolvedRustCrate {
                    crate_dir: dir,
                    cargo_toml: cargo,
                    tauri_conf,
                    framework: meta.framework,
                },
            ));
        }
    }
    Ok(best.map(|(_, resolved)| resolved))
}

fn parse_cargo_workspace_members(toml_text: &str) -> (Vec<String>, Vec<String>) {
    let mut members = Vec::new();
    let mut excludes = Vec::new();
    let mut in_workspace = false;
    let mut active_key: Option<&str> = None;

    for raw_line in toml_text.lines().take(MANIFEST_LINES_MAX) {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_workspace = line.trim_matches(['[', ']']).trim() == "workspace";
            active_key = None;
            continue;
        }
        if !in_workspace {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let k = key.trim();
            active_key = match k {
                "members" => Some("members"),
                "exclude" => Some("exclude"),
                _ => None,
            };
            push_toml_array_tokens(val, active_key, &mut members, &mut excludes);
            if val.contains(']') {
                active_key = None;
            }
        } else if active_key.is_some() {
            push_toml_array_tokens(line, active_key, &mut members, &mut excludes);
            if line.contains(']') {
                active_key = None;
            }
        }
    }
    (members, excludes)
}

fn push_toml_array_tokens(
    fragment: &str,
    active_key: Option<&str>,
    members: &mut Vec<String>,
    excludes: &mut Vec<String>,
) {
    let target = match active_key {
        Some("members") => members,
        Some("exclude") => excludes,
        _ => return,
    };
    for tok in extract_quoted_tokens(fragment) {
        if !tok.is_empty() && !tok.contains("..") && !tok.starts_with('/') {
            target.push(tok);
        }
    }
}

fn expand_cargo_workspace_dirs(
    project_dir: &Path,
    members: &[String],
    excludes: &[String],
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let exclude_set: BTreeSet<String> = excludes.iter().cloned().collect();
    for pat in members {
        if dirs.len() >= 512 {
            break;
        }
        if let Some(prefix) = pat.strip_suffix("/*") {
            let parent = if prefix.is_empty() {
                project_dir.to_path_buf()
            } else {
                project_dir.join(prefix)
            };
            let Ok(entries) = fs::read_dir(parent) else {
                continue;
            };
            let mut subdirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            subdirs.sort();
            for sub in subdirs {
                let rel = sub
                    .strip_prefix(project_dir)
                    .unwrap_or(&sub)
                    .to_string_lossy()
                    .replace('\\', "/");
                if !exclude_set.contains(&rel) {
                    dirs.push(sub);
                }
                if dirs.len() >= 512 {
                    break;
                }
            }
        } else if !pat.contains('*') && !exclude_set.contains(pat.as_str()) {
            let abs = project_dir.join(pat);
            if abs.is_dir() {
                dirs.push(abs);
            }
        }
    }
    dirs
}

// ---------------------------------------------------------------------------
// 1. Bounded `.xcworkspace/contents.xcworkspacedata` XML parser
// ---------------------------------------------------------------------------

/// Entry classification for a `<FileRef>` inside `contents.xcworkspacedata`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceEntryKind {
    /// Xcode project directory (`.xcodeproj`).
    XcodeProj,
    /// `SwiftPM` package reference.
    SwiftPackage,
    /// Other workspace file or group reference.
    Other,
}

/// Validated `<FileRef>` entry from `.xcworkspace/contents.xcworkspacedata`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceFileRef {
    /// Raw `location="..."` attribute value from XML.
    pub raw_location: String,
    /// Path resolved against `workspace_parent` and validated to stay contained.
    pub resolved_path: PathBuf,
    /// Classified entry kind.
    pub kind: WorkspaceEntryKind,
}

/// Parsed `.xcworkspace/contents.xcworkspacedata` manifest.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct XcWorkspaceManifest {
    /// Parent directory containing the `.xcworkspace` bundle.
    pub workspace_path: PathBuf,
    /// All validated `<FileRef>` entries.
    pub file_refs: Vec<WorkspaceFileRef>,
    /// Extracted `.xcodeproj` paths contained within the workspace.
    pub project_paths: Vec<PathBuf>,
}

/// Reads and parses `<xcworkspace_dir>/contents.xcworkspacedata` with strict path-containment.
///
/// # Errors
///
/// Returns [`XdevError`] when the file is missing, oversized, malformed XML, or escapes the
/// workspace root via `..` or absolute paths.
pub fn read_xcworkspace(xcworkspace_dir: &Path) -> Result<XcWorkspaceManifest, XdevError> {
    let xml_path = xcworkspace_dir.join("contents.xcworkspacedata");
    let xml = read_bounded_utf8(&xml_path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let workspace_parent = xcworkspace_dir.parent().unwrap_or(xcworkspace_dir);
    parse_xcworkspace_xml(&xml, workspace_parent)
}

/// Parses `contents.xcworkspacedata` XML text and validates path containment under `workspace_root`.
///
/// # Errors
///
/// Returns [`XdevError`] when XML structure is malformed, entry bounds are exceeded, or any
/// `location` attribute attempts `..` traversal or an `absolute:` / `developer:` escape.
pub fn parse_xcworkspace_xml(
    xml: &str,
    workspace_root: &Path,
) -> Result<XcWorkspaceManifest, XdevError> {
    let mut group_stack: Vec<PathBuf> = Vec::new();
    let mut file_refs = Vec::new();
    let mut project_set = BTreeSet::new();
    let mut saw_workspace_tag = false;
    let mut idx = 0usize;
    let bytes = xml.as_bytes();

    while idx < bytes.len() {
        let Some(lt_off) = xml.get(idx..).and_then(|s| s.find('<')) else {
            break;
        };
        let lt = idx + lt_off;
        if xml.get(lt..).is_some_and(|s| s.starts_with("<!--")) {
            let Some(end) = xml.get(lt + 4..).and_then(|s| s.find("-->")) else {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    "unterminated XML comment in contents.xcworkspacedata",
                ));
            };
            idx = lt + 4 + end + 3;
            continue;
        }
        let Some(gt_off) = xml.get(lt + 1..).and_then(|s| s.find('>')) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "unterminated XML tag in contents.xcworkspacedata",
            ));
        };
        let tag_body = xml.get(lt + 1..lt + 1 + gt_off).unwrap_or("").trim();
        idx = lt + 1 + gt_off + 1;
        process_workspace_tag(
            tag_body,
            workspace_root,
            &mut saw_workspace_tag,
            &mut group_stack,
            &mut file_refs,
            &mut project_set,
        )?;
    }

    if !saw_workspace_tag {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "contents.xcworkspacedata is missing <Workspace> root element",
        ));
    }

    Ok(XcWorkspaceManifest {
        workspace_path: workspace_root.to_path_buf(),
        file_refs,
        project_paths: project_set.into_iter().collect(),
    })
}

fn process_workspace_tag(
    tag_body: &str,
    workspace_root: &Path,
    saw_workspace_tag: &mut bool,
    group_stack: &mut Vec<PathBuf>,
    file_refs: &mut Vec<WorkspaceFileRef>,
    project_set: &mut BTreeSet<PathBuf>,
) -> Result<(), XdevError> {
    if tag_body.is_empty() || tag_body.starts_with('?') || tag_body.starts_with('!') {
        return Ok(());
    }
    let self_closing = tag_body.ends_with('/');
    let trimmed = tag_body.trim_end_matches('/').trim();
    let tag_name = trimmed.split_whitespace().next().unwrap_or("");
    match tag_name {
        "Workspace" => *saw_workspace_tag = true,
        "/Workspace" => group_stack.clear(),
        "Group" => {
            if !self_closing {
                if group_stack.len() >= WORKSPACE_GROUP_DEPTH_MAX {
                    return Err(XdevError::new(
                        ErrorCode::InvalidManifest,
                        "contents.xcworkspacedata <Group> nesting exceeds depth limit",
                    ));
                }
                let next_prefix = match extract_xml_attr(trimmed, "location") {
                    Some(loc) => resolve_workspace_location(&loc, group_stack)?,
                    None => current_group_prefix(group_stack),
                };
                group_stack.push(next_prefix);
            }
        }
        "/Group" => {
            let _ = group_stack.pop();
        }
        "FileRef" => {
            if file_refs.len() >= WORKSPACE_REFS_MAX {
                return Err(XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    format!(
                        "contents.xcworkspacedata exceeds {WORKSPACE_REFS_MAX} <FileRef> entries"
                    ),
                ));
            }
            let loc = extract_xml_attr(trimmed, "location").ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidManifest,
                    "<FileRef> in contents.xcworkspacedata is missing location attribute",
                )
            })?;
            let rel_path = resolve_workspace_location(&loc, group_stack)?;
            let resolved_path = workspace_root.join(&rel_path);
            let kind = classify_workspace_entry(&rel_path, &resolved_path);
            if kind == WorkspaceEntryKind::XcodeProj {
                project_set.insert(resolved_path.clone());
            }
            file_refs.push(WorkspaceFileRef {
                raw_location: loc,
                resolved_path,
                kind,
            });
        }
        _ => {}
    }
    Ok(())
}

fn current_group_prefix(group_stack: &[PathBuf]) -> PathBuf {
    group_stack.last().cloned().unwrap_or_default()
}

fn resolve_workspace_location(
    raw_location: &str,
    group_stack: &[PathBuf],
) -> Result<PathBuf, XdevError> {
    let Some((scheme, rest)) = raw_location.split_once(':') else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid xcworkspace location '{raw_location}': missing scheme prefix"),
        ));
    };
    let base_prefix = match scheme {
        "group" => current_group_prefix(group_stack),
        "container" | "self" => PathBuf::new(),
        other => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "refusing xcworkspace location with unsupported/escaping scheme '{other}': {raw_location}"
                ),
            ));
        }
    };

    let clean_rel = validate_contained_rel_path(rest, raw_location)?;
    let combined = if base_prefix.as_os_str().is_empty() {
        clean_rel
    } else {
        base_prefix.join(clean_rel)
    };
    if combined.as_os_str().is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("empty path in xcworkspace location '{raw_location}'"),
        ));
    }
    Ok(combined)
}

fn validate_contained_rel_path(rel: &str, context: &str) -> Result<PathBuf, XdevError> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("refusing invalid or absolute xcworkspace path '{context}'"),
        ));
    }
    let candidate = Path::new(rel);
    if candidate.is_absolute() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("refusing absolute xcworkspace path '{context}'"),
        ));
    }
    let mut normalized = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::Normal(seg) => normalized.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "refusing parent-traversal or root escape in xcworkspace path '{context}'"
                    ),
                ));
            }
        }
    }
    Ok(normalized)
}

fn classify_workspace_entry(rel_path: &Path, resolved_path: &Path) -> WorkspaceEntryKind {
    if rel_path.extension().and_then(|e| e.to_str()) == Some("xcodeproj") {
        WorkspaceEntryKind::XcodeProj
    } else if resolved_path.join("Package.swift").is_file()
        || rel_path.file_name().and_then(|n| n.to_str()) == Some("Package.swift")
    {
        WorkspaceEntryKind::SwiftPackage
    } else {
        WorkspaceEntryKind::Other
    }
}

fn extract_xml_attr(tag_body: &str, attr_name: &str) -> Option<String> {
    let mut offset = 0usize;
    while let Some(rel_pos) = tag_body.get(offset..)?.find(attr_name) {
        let pos = offset + rel_pos;
        let has_boundary = match pos.checked_sub(1) {
            None => true,
            Some(prev_idx) => tag_body
                .as_bytes()
                .get(prev_idx)
                .is_some_and(u8::is_ascii_whitespace),
        };
        let after_attr = pos + attr_name.len();
        if has_boundary
            && let Some(after_eq) = tag_body
                .get(after_attr..)?
                .trim_start()
                .strip_prefix('=')
                .map(str::trim_start)
            && let Some(quote) = after_eq.chars().next()
            && (quote == '"' || quote == '\'')
            && let Some(rest) = after_eq.get(1..)
            && let Some(end) = rest.find(quote)
        {
            return rest.get(..end).map(str::to_owned);
        }
        offset = after_attr;
    }
    None
}

// ---------------------------------------------------------------------------
// 2. Pure `xcodebuild` CLI parser and `SwiftBuildPlan`
// ---------------------------------------------------------------------------

/// `xcodebuild` build action tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum XcodebuildAction {
    /// Standard target build (`build`).
    Build,
    /// Unit or UI test execution (`test`).
    Test,
    /// Archive build (`archive`).
    Archive,
    /// Clean derived build outputs (`clean`).
    Clean,
    /// Compile test bundles without running (`build-for-testing`).
    BuildForTesting,
    /// Execute prebuilt `.xctestrun` bundles (`test-without-building`).
    TestWithoutBuilding,
    /// Static analysis (`analyze`).
    Analyze,
}

impl XcodebuildAction {
    /// Canonical `xcodebuild` / `swbuild` CLI token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Test => "test",
            Self::Archive => "archive",
            Self::Clean => "clean",
            Self::BuildForTesting => "build-for-testing",
            Self::TestWithoutBuilding => "test-without-building",
            Self::Analyze => "analyze",
        }
    }
}

/// Container type targeted by `SwiftBuild`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum XcodeContainerKind {
    /// `.xcworkspace` multi-project workspace.
    Workspace,
    /// Standalone `.xcodeproj` bundle.
    Project,
    /// Direct `SwiftPM` package directory (`Package.swift`).
    SwiftPackage,
    /// `Tuist` manifest (`Project.swift` / `Workspace.swift`) before `.xcodeproj` generation.
    TuistManifest,
    /// `XcodeGen` specification (`project.yml` / `project-*.yml`) before `.xcodeproj` generation.
    XcodeGenSpec,
}

/// Primary execution or query mode requested on `xcodebuild`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum XcodebuildMode {
    /// Standard build, test, archive, or clean action mode.
    #[default]
    Action,
    /// `-exportArchive` mode exporting an `.xcarchive`.
    ExportArchive,
    /// `-showBuildSettings` query mode.
    ShowBuildSettings,
    /// `-list` query mode.
    List,
    /// `-version` query mode.
    Version,
    /// `-showsdks` query mode.
    ShowSdks,
}

/// Parsed `xcodebuild` CLI flags and actions.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct XcodebuildCommand {
    /// `-project <path>`.
    pub project: Option<PathBuf>,
    /// `-workspace <path>`.
    pub workspace: Option<PathBuf>,
    /// `-scheme <name>`.
    pub scheme: Option<String>,
    /// `-configuration <Debug|Release|...>`.
    pub configuration: Option<String>,
    /// `-sdk <sdk>`.
    pub sdk: Option<String>,
    /// One or more `-destination <spec>` flags.
    pub destinations: Vec<String>,
    /// `-derivedDataPath <dir>`.
    pub derived_data_path: Option<PathBuf>,
    /// `-archivePath <path>`.
    pub archive_path: Option<PathBuf>,
    /// `-exportOptionsPlist <path>`.
    pub export_options_plist: Option<PathBuf>,
    /// `-exportPath <dir>`.
    pub export_path: Option<PathBuf>,
    /// Primary execution or query mode (`Action`, `ExportArchive`, `ShowBuildSettings`, `List`, etc.).
    pub mode: XcodebuildMode,
    /// `-json` or `--json` structured output request.
    pub json: bool,
    /// Explicit build actions (`build`, `test`, `archive`, `clean`, etc.).
    pub actions: Vec<XcodebuildAction>,
    /// Command-line `KEY=VALUE` build settings overrides.
    pub build_settings: BTreeMap<String, String>,
}

/// Pure-Rust build plan targeting Apple `SwiftBuild` (`swbuild` / `swift-build`) and `toolset-swb.json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SwiftBuildPlan {
    /// Selected Xcode container kind (`workspace`, `project`, or `swift_package`).
    pub container_kind: XcodeContainerKind,
    /// Path to `.xcworkspace`, `.xcodeproj`, or package directory.
    pub container_path: PathBuf,
    /// All `.xcodeproj` paths resolved from the workspace or project.
    pub resolved_projects: Vec<PathBuf>,
    /// Discovered Xcode schemes.
    pub schemes: Vec<String>,
    /// Effective scheme selected for execution.
    pub selected_scheme: Option<String>,
    /// Build configuration (`Debug`, `Release`, or custom configuration name).
    pub configuration: String,
    /// Target Darwin SDK (`iphoneos`, `iphonesimulator`, etc.).
    pub sdk: String,
    /// Resolved `SwiftBuild` destination specifier.
    pub destination: String,
    /// `DerivedData` root inside `.xdev/build` unless explicitly overridden.
    pub derived_data_path: PathBuf,
    /// Optional `.xcarchive` destination path.
    pub archive_path: Option<PathBuf>,
    /// Optional exported `.ipa` / product directory.
    pub export_path: Option<PathBuf>,
    /// Optional `ExportOptions.plist` path.
    pub export_options_plist: Option<PathBuf>,
    /// Ordered build actions (`build`, `test`, `archive`, `clean`).
    pub actions: Vec<String>,
    /// Path to Darwin SDK `toolset-swb.json` when available.
    pub toolset_swb_json: Option<PathBuf>,
    /// Deterministic argument list passed to `swbuild` / `swift-build`.
    pub swbuild_args: Vec<String>,
    /// Command-line `KEY=VALUE` build-setting overrides.
    pub build_settings_overrides: BTreeMap<String, String>,
}

/// Summary produced by `xcodebuild -list` in pure Rust.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct XcodeListReport {
    /// Container display name.
    pub name: String,
    /// Native targets discovered in `project.pbxproj`.
    pub targets: Vec<String>,
    /// Build configuration names discovered in `project.pbxproj`.
    pub configurations: Vec<String>,
    /// Shared or inferred scheme names.
    pub schemes: Vec<String>,
}

/// Target build settings entry produced by `xcodebuild -showBuildSettings` in pure Rust.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct XcodeBuildSettingsReport {
    /// Build action name (`build`).
    pub action: String,
    /// Target name.
    pub target: String,
    /// Resolved build settings map.
    pub build_settings: BTreeMap<String, String>,
}

/// Parses `xcodebuild` command-line arguments without touching ambient process state.
///
/// # Errors
///
/// Returns [`XdevError`] when argument limits are exceeded, flags lack values, mutually exclusive
/// `-project` and `-workspace` are both passed, or `-exportArchive` is missing required paths.
pub fn parse_xcodebuild_args(args: &[String]) -> Result<XcodebuildCommand, XdevError> {
    if args.len() > XCODEBUILD_ARGS_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("xcodebuild argument count exceeds {XCODEBUILD_ARGS_MAX}"),
        ));
    }
    let mut cmd = XcodebuildCommand::default();
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        let next = args.get(idx + 1).map(String::as_str);
        idx += apply_xcodebuild_token(token, next, &mut cmd)?;
    }
    validate_xcodebuild_command(&cmd)?;
    Ok(cmd)
}

fn apply_xcodebuild_token(
    token: &str,
    next: Option<&str>,
    cmd: &mut XcodebuildCommand,
) -> Result<usize, XdevError> {
    match token {
        "-project" => {
            cmd.project = Some(PathBuf::from(require_xb_value(token, next)?));
            Ok(2)
        }
        "-workspace" => {
            cmd.workspace = Some(PathBuf::from(require_xb_value(token, next)?));
            Ok(2)
        }
        "-scheme" => {
            cmd.scheme = Some(require_xb_value(token, next)?.to_owned());
            Ok(2)
        }
        "-configuration" => {
            cmd.configuration = Some(require_xb_value(token, next)?.to_owned());
            Ok(2)
        }
        "-sdk" => {
            cmd.sdk = Some(require_xb_value(token, next)?.to_owned());
            Ok(2)
        }
        "-destination" => {
            cmd.destinations
                .push(require_xb_value(token, next)?.to_owned());
            Ok(2)
        }
        "-derivedDataPath" => {
            cmd.derived_data_path = Some(PathBuf::from(require_xb_value(token, next)?));
            Ok(2)
        }
        "-archivePath" => {
            cmd.archive_path = Some(PathBuf::from(require_xb_value(token, next)?));
            Ok(2)
        }
        "-exportOptionsPlist" => {
            cmd.export_options_plist = Some(PathBuf::from(require_xb_value(token, next)?));
            Ok(2)
        }
        "-exportPath" => {
            cmd.export_path = Some(PathBuf::from(require_xb_value(token, next)?));
            Ok(2)
        }
        _ => apply_xcodebuild_misc_token(token, next, cmd),
    }
}

fn apply_xcodebuild_misc_token(
    token: &str,
    next: Option<&str>,
    cmd: &mut XcodebuildCommand,
) -> Result<usize, XdevError> {
    match token {
        "-exportArchive" => {
            cmd.mode = XcodebuildMode::ExportArchive;
            Ok(1)
        }
        "-showBuildSettings" => {
            cmd.mode = XcodebuildMode::ShowBuildSettings;
            Ok(1)
        }
        "-list" => {
            cmd.mode = XcodebuildMode::List;
            Ok(1)
        }
        "-version" => {
            cmd.mode = XcodebuildMode::Version;
            Ok(1)
        }
        "-showsdks" => {
            cmd.mode = XcodebuildMode::ShowSdks;
            Ok(1)
        }
        "-json" | "--json" => {
            cmd.json = true;
            Ok(1)
        }
        "-quiet" | "-allowProvisioningUpdates" | "-skipUnavailableActions" => Ok(1),
        "-target"
        | "-xcconfig"
        | "-arch"
        | "-jobs"
        | "-resultBundlePath"
        | "-destination-timeout"
        | "-enableCodeCoverage" => {
            let _ = require_xb_value(token, next)?;
            Ok(2)
        }
        "build" => Ok(push_xb_action(cmd, XcodebuildAction::Build)),
        "test" => Ok(push_xb_action(cmd, XcodebuildAction::Test)),
        "archive" => Ok(push_xb_action(cmd, XcodebuildAction::Archive)),
        "clean" => Ok(push_xb_action(cmd, XcodebuildAction::Clean)),
        "build-for-testing" => Ok(push_xb_action(cmd, XcodebuildAction::BuildForTesting)),
        "test-without-building" => Ok(push_xb_action(cmd, XcodebuildAction::TestWithoutBuilding)),
        "analyze" => Ok(push_xb_action(cmd, XcodebuildAction::Analyze)),
        other => {
            if let Some((key, val)) = other.split_once('=')
                && !key.is_empty()
                && !key.starts_with('-')
            {
                cmd.build_settings.insert(key.to_owned(), val.to_owned());
                return Ok(1);
            }
            Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("unsupported or invalid xcodebuild argument: '{other}'"),
            ))
        }
    }
}

fn push_xb_action(cmd: &mut XcodebuildCommand, action: XcodebuildAction) -> usize {
    cmd.actions.push(action);
    1
}

fn require_xb_value<'a>(flag: &str, next: Option<&'a str>) -> Result<&'a str, XdevError> {
    match next {
        Some(val) if !val.is_empty() && !val.starts_with('-') => Ok(val),
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("missing value for xcodebuild flag {flag}"),
        )),
    }
}

fn validate_xcodebuild_command(cmd: &XcodebuildCommand) -> Result<(), XdevError> {
    if cmd.project.is_some() && cmd.workspace.is_some() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "cannot pass both -project and -workspace to xcodebuild",
        ));
    }
    if cmd.mode == XcodebuildMode::ExportArchive
        && (cmd.archive_path.is_none() || cmd.export_path.is_none())
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "xcodebuild -exportArchive requires both -archivePath and -exportPath",
        ));
    }
    Ok(())
}

/// Plans an Apple `SwiftBuild` (`swbuild`) invocation from `project_dir` and [`XcodebuildCommand`].
///
/// # Errors
///
/// Returns [`XdevError`] when no `.xcworkspace`, `.xcodeproj`, or `Package.swift` exists, when
/// `.xcworkspace/contents.xcworkspacedata` fails containment, or when `Bazel` `rules_apple` is
/// detected without a supported Xcode container.
pub fn plan_swift_build(
    project_dir: &Path,
    cmd: &XcodebuildCommand,
    build_root: &Path,
    toolset_swb_json: Option<&Path>,
) -> Result<SwiftBuildPlan, XdevError> {
    check_bazel_rules_apple_unsupported(project_dir)?;
    let (container_kind, container_path, resolved_projects) =
        resolve_xcode_container(project_dir, cmd)?;
    let schemes = collect_xcode_schemes(project_dir, &container_path, &resolved_projects);
    let selected_scheme = cmd.scheme.clone().or_else(|| schemes.first().cloned());
    let configuration = cmd
        .configuration
        .clone()
        .unwrap_or_else(|| "Debug".to_owned());
    let (sdk, destination) = resolve_sdk_and_destination(cmd);
    let derived_data_path = cmd
        .derived_data_path
        .clone()
        .unwrap_or_else(|| build_root.join("swiftbuild").join("DerivedData"));
    let actions: Vec<String> = if cmd.actions.is_empty() {
        vec!["build".to_owned()]
    } else {
        cmd.actions.iter().map(|a| a.as_str().to_owned()).collect()
    };

    let swbuild_args = build_swbuild_args(&SwbuildArgSpec {
        container_kind,
        container_path: &container_path,
        scheme: selected_scheme.as_deref(),
        configuration: &configuration,
        destination: &destination,
        derived_data_path: &derived_data_path,
        toolset_swb_json,
        actions: &actions,
        build_settings: &cmd.build_settings,
    });

    Ok(SwiftBuildPlan {
        container_kind,
        container_path,
        resolved_projects,
        schemes,
        selected_scheme,
        configuration,
        sdk,
        destination,
        derived_data_path,
        archive_path: cmd.archive_path.clone(),
        export_path: cmd.export_path.clone(),
        export_options_plist: cmd.export_options_plist.clone(),
        actions,
        toolset_swb_json: toolset_swb_json.map(Path::to_path_buf),
        swbuild_args,
        build_settings_overrides: cmd.build_settings.clone(),
    })
}

fn resolve_xcode_container(
    project_dir: &Path,
    cmd: &XcodebuildCommand,
) -> Result<(XcodeContainerKind, PathBuf, Vec<PathBuf>), XdevError> {
    if let Some(ws) = &cmd.workspace {
        let abs = resolve_container_path(project_dir, ws);
        let manifest = read_xcworkspace(&abs)?;
        return Ok((XcodeContainerKind::Workspace, abs, manifest.project_paths));
    }
    if let Some(proj) = &cmd.project {
        let abs = resolve_container_path(project_dir, proj);
        if !abs.is_dir() {
            return Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("Xcode project does not exist: {}", abs.display()),
            ));
        }
        return Ok((XcodeContainerKind::Project, abs.clone(), vec![abs]));
    }
    let tools = inspect_ecosystem_tools(project_dir)?;
    if let Some(ws_rel) = tools.xcworkspace_paths.first() {
        let abs = project_dir.join(ws_rel);
        let manifest = read_xcworkspace(&abs)?;
        return Ok((XcodeContainerKind::Workspace, abs, manifest.project_paths));
    }
    if let Some(proj_rel) = tools.xcodeproj_paths.first() {
        let abs = project_dir.join(proj_rel);
        return Ok((XcodeContainerKind::Project, abs.clone(), vec![abs]));
    }
    if let Some(rel_manifest) = &tools.tuist_manifest {
        return Ok((
            XcodeContainerKind::TuistManifest,
            project_dir.join(rel_manifest),
            Vec::new(),
        ));
    }
    if let Some(rel_spec) = &tools.xcodegen_spec {
        return Ok((
            XcodeContainerKind::XcodeGenSpec,
            project_dir.join(rel_spec),
            Vec::new(),
        ));
    }
    if project_dir.join("Package.swift").is_file() {
        return Ok((
            XcodeContainerKind::SwiftPackage,
            project_dir.to_path_buf(),
            Vec::new(),
        ));
    }
    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "no .xcworkspace, .xcodeproj, Tuist manifest, XcodeGen spec, or Package.swift found in {}",
            project_dir.display()
        ),
    ))
}

fn resolve_container_path(project_dir: &Path, given: &Path) -> PathBuf {
    if given.is_absolute() {
        given.to_path_buf()
    } else {
        project_dir.join(given)
    }
}

fn resolve_sdk_and_destination(cmd: &XcodebuildCommand) -> (String, String) {
    if let Some(dest) = cmd.destinations.first() {
        let sdk = cmd.sdk.clone().unwrap_or_else(|| {
            if dest.contains("Simulator") {
                "iphonesimulator".to_owned()
            } else {
                "iphoneos".to_owned()
            }
        });
        return (sdk, dest.clone());
    }
    let sdk = cmd.sdk.clone().unwrap_or_else(|| "iphoneos".to_owned());
    let dest = if sdk.starts_with("iphonesimulator") {
        "generic/platform=iOS Simulator".to_owned()
    } else if sdk.starts_with("appletvsimulator") {
        "generic/platform=tvOS Simulator".to_owned()
    } else if sdk.starts_with("appletvos") {
        "generic/platform=tvOS".to_owned()
    } else if sdk.starts_with("watchsimulator") {
        "generic/platform=watchOS Simulator".to_owned()
    } else if sdk.starts_with("watchos") {
        "generic/platform=watchOS".to_owned()
    } else {
        "generic/platform=iOS".to_owned()
    };
    (sdk, dest)
}

struct SwbuildArgSpec<'a> {
    container_kind: XcodeContainerKind,
    container_path: &'a Path,
    scheme: Option<&'a str>,
    configuration: &'a str,
    destination: &'a str,
    derived_data_path: &'a Path,
    toolset_swb_json: Option<&'a Path>,
    actions: &'a [String],
    build_settings: &'a BTreeMap<String, String>,
}

fn build_swbuild_args(spec: &SwbuildArgSpec<'_>) -> Vec<String> {
    let mut args = Vec::new();
    match spec.container_kind {
        XcodeContainerKind::Workspace => {
            args.push("--workspace".to_owned());
            args.push(spec.container_path.to_string_lossy().into_owned());
        }
        XcodeContainerKind::Project => {
            args.push("--project".to_owned());
            args.push(spec.container_path.to_string_lossy().into_owned());
        }
        XcodeContainerKind::SwiftPackage => {
            args.push("--package-path".to_owned());
            args.push(spec.container_path.to_string_lossy().into_owned());
        }
        XcodeContainerKind::TuistManifest | XcodeContainerKind::XcodeGenSpec => {
            return args;
        }
    }
    if let Some(s) = spec.scheme {
        args.push("--scheme".to_owned());
        args.push(s.to_owned());
    }
    args.push("--configuration".to_owned());
    args.push(spec.configuration.to_owned());
    args.push("--destination".to_owned());
    args.push(spec.destination.to_owned());
    args.push("--derived-data-path".to_owned());
    args.push(spec.derived_data_path.to_string_lossy().into_owned());
    if let Some(toolset) = spec.toolset_swb_json {
        args.push("--toolset".to_owned());
        args.push(toolset.to_string_lossy().into_owned());
    }
    args.extend(spec.actions.iter().cloned());
    for (key, value) in spec.build_settings {
        args.push(format!("{key}={value}"));
    }
    args
}

/// Xcode container that `xcodebuild` opens for a project directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XcodeContainer {
    /// Container type.
    pub kind: XcodeContainerKind,
    /// Path of the workspace, project or manifest.
    pub path: PathBuf,
    /// Shared or inferred scheme names.
    pub schemes: Vec<String>,
}

/// Finds the workspace or project of `project_dir` and its schemes.
///
/// # Errors
///
/// Returns [`XdevError`] when no Xcode project/workspace can be resolved.
pub fn inspect_xcode_container(project_dir: &Path) -> Result<XcodeContainer, XdevError> {
    check_bazel_rules_apple_unsupported(project_dir)?;
    let (kind, path, projects) =
        resolve_xcode_container(project_dir, &XcodebuildCommand::default())?;
    let schemes = collect_xcode_schemes(project_dir, &path, &projects);
    Ok(XcodeContainer {
        kind,
        path,
        schemes,
    })
}

/// Inspects targets, configurations, and schemes for `xcodebuild -list` in pure Rust.
///
/// # Errors
///
/// Returns [`XdevError`] when no Xcode project/workspace can be resolved or `project.pbxproj` fails.
pub fn inspect_xcode_list(
    project_dir: &Path,
    cmd: &XcodebuildCommand,
) -> Result<XcodeListReport, XdevError> {
    check_bazel_rules_apple_unsupported(project_dir)?;
    let (container_kind, container_path, resolved_projects) =
        resolve_xcode_container(project_dir, cmd)?;
    let name_source = match container_kind {
        XcodeContainerKind::TuistManifest
        | XcodeContainerKind::XcodeGenSpec
        | XcodeContainerKind::SwiftPackage => project_dir,
        XcodeContainerKind::Workspace | XcodeContainerKind::Project => &container_path,
    };
    let container_name = name_source.file_stem().map_or_else(
        || "Project".to_owned(),
        |s| s.to_string_lossy().into_owned(),
    );
    let schemes = collect_xcode_schemes(project_dir, &container_path, &resolved_projects);
    let mut target_set = BTreeSet::new();
    let mut config_set = BTreeSet::new();
    for proj in &resolved_projects {
        let pbx_path = proj.join("project.pbxproj");
        if pbx_path.is_file() {
            let meta = read_pbxproj(&pbx_path)?;
            for target in &meta.app_targets {
                target_set.insert(target.name.clone());
                for cfg_name in target.configurations.keys() {
                    config_set.insert(cfg_name.clone());
                }
            }
        }
    }
    if config_set.is_empty() {
        config_set.insert("Debug".to_owned());
        config_set.insert("Release".to_owned());
    }
    Ok(XcodeListReport {
        name: container_name,
        targets: target_set.into_iter().collect(),
        configurations: config_set.into_iter().collect(),
        schemes,
    })
}

/// Inspects `project.pbxproj` targets for `xcodebuild -showBuildSettings` in pure Rust.
///
/// # Errors
///
/// Returns [`XdevError`] when container resolution or `project.pbxproj` parsing fails.
pub fn inspect_xcode_build_settings(
    project_dir: &Path,
    cmd: &XcodebuildCommand,
    derived_data_dir: &Path,
) -> Result<Vec<XcodeBuildSettingsReport>, XdevError> {
    check_bazel_rules_apple_unsupported(project_dir)?;
    let (_, _, resolved_projects) = resolve_xcode_container(project_dir, cmd)?;
    let config_name = cmd.configuration.as_deref().unwrap_or("Debug");
    let (sdk, _) = resolve_sdk_and_destination(cmd);
    let mut reports = Vec::new();
    for proj in &resolved_projects {
        let pbx_path = proj.join("project.pbxproj");
        if !pbx_path.is_file() {
            continue;
        }
        let meta = read_pbxproj(&pbx_path)?;
        append_target_settings_reports(
            &meta,
            cmd,
            config_name,
            &sdk,
            derived_data_dir,
            &mut reports,
        );
    }
    Ok(reports)
}

fn append_target_settings_reports(
    meta: &PbxProjectMetadata,
    cmd: &XcodebuildCommand,
    config_name: &str,
    sdk: &str,
    derived_data_dir: &Path,
    reports: &mut Vec<XcodeBuildSettingsReport>,
) {
    let products_dir = derived_data_dir
        .join("Build/Products")
        .join(format!("{config_name}-{sdk}"));
    for target in &meta.app_targets {
        if let Some(scheme) = &cmd.scheme
            && !target.name.eq_ignore_ascii_case(scheme)
            && meta.app_targets.len() > 1
        {
            continue;
        }
        let mut settings = BTreeMap::new();
        let prod_name = target
            .product_name
            .clone()
            .unwrap_or_else(|| target.name.clone());
        settings.insert("CONFIGURATION".to_owned(), config_name.to_owned());
        settings.insert("SDK_NAME".to_owned(), sdk.to_owned());
        settings.insert("TARGET_NAME".to_owned(), target.name.clone());
        settings.insert("PRODUCT_NAME".to_owned(), prod_name.clone());
        settings.insert("FULL_PRODUCT_NAME".to_owned(), format!("{prod_name}.app"));
        settings.insert("WRAPPER_EXTENSION".to_owned(), "app".to_owned());
        settings.insert(
            "BUILT_PRODUCTS_DIR".to_owned(),
            products_dir.to_string_lossy().into_owned(),
        );
        settings.insert(
            "TARGET_BUILD_DIR".to_owned(),
            products_dir.to_string_lossy().into_owned(),
        );
        let cfg = target
            .configurations
            .get(config_name)
            .or_else(|| target.configurations.values().next());
        if let Some(cfg) = cfg {
            if let Some(bid) = &cfg.bundle_identifier {
                settings.insert("PRODUCT_BUNDLE_IDENTIFIER".to_owned(), bid.clone());
            }
            if let Some(plist) = &cfg.info_plist_file {
                settings.insert("INFOPLIST_FILE".to_owned(), plist.clone());
            }
            if let Some(dt) = &cfg.deployment_target {
                settings.insert("IPHONEOS_DEPLOYMENT_TARGET".to_owned(), dt.clone());
            }
            if let Some(sv) = &cfg.swift_version {
                settings.insert("SWIFT_VERSION".to_owned(), sv.clone());
            }
            if let Some(fam) = &cfg.targeted_device_family {
                settings.insert("TARGETED_DEVICE_FAMILY".to_owned(), fam.clone());
            }
        }
        for (k, v) in &cmd.build_settings {
            settings.insert(k.clone(), v.clone());
        }
        reports.push(XcodeBuildSettingsReport {
            action: "build".to_owned(),
            target: target.name.clone(),
            build_settings: settings,
        });
    }
}

fn collect_xcode_schemes(
    project_dir: &Path,
    container_path: &Path,
    resolved_projects: &[PathBuf],
) -> Vec<String> {
    let mut schemes = BTreeSet::new();
    collect_xcschemes_from_container(container_path, &mut schemes);
    for proj in resolved_projects {
        collect_xcschemes_from_container(proj, &mut schemes);
        let pbx = proj.join("project.pbxproj");
        if pbx.is_file()
            && let Ok(meta) = read_pbxproj(&pbx)
        {
            for target in meta.app_targets {
                schemes.insert(target.name);
            }
        }
    }
    if schemes.is_empty()
        && let Some(stem) = project_dir.file_name().and_then(|s| s.to_str())
    {
        schemes.insert(stem.to_owned());
    }
    schemes.into_iter().collect()
}

fn collect_xcschemes_from_container(container: &Path, schemes: &mut BTreeSet<String>) {
    let dir = container.join("xcshareddata/xcschemes");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("xcscheme")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            schemes.insert(stem.to_owned());
        }
    }
}

// ---------------------------------------------------------------------------
// 3. `Flutter` (`pubspec.yaml` bounded line parser -> `FlutterBuildPlan`)
// ---------------------------------------------------------------------------

/// Parsed `Flutter` `pubspec.yaml` metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FlutterPubspec {
    /// `name` field from `pubspec.yaml`.
    pub name: String,
    /// Raw `version` string (for example `1.0.0+1`).
    pub version: Option<String>,
    /// Semantic version part before `+` (`CFBundleShortVersionString`).
    pub build_name: Option<String>,
    /// Build number part after `+` (`CFBundleVersion`).
    pub build_number: Option<String>,
    /// Whether `dependencies.flutter.sdk: flutter` was declared.
    pub has_flutter_sdk: bool,
    /// Non-SDK package dependencies declared under `dependencies:`.
    pub plugin_dependencies: Vec<String>,
}

/// Pure-Rust `Flutter` iOS build plan enforcing `arm64` device `Release` semantics.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FlutterBuildPlan {
    /// Application name from `pubspec.yaml`.
    pub app_name: String,
    /// Path to `pubspec.yaml`.
    pub pubspec_path: PathBuf,
    /// Semantic version (`BUILD_NAME`).
    pub build_name: Option<String>,
    /// Build number (`BUILD_NUMBER`).
    pub build_number: Option<String>,
    /// Requested CLI configuration.
    pub requested_configuration: BuildConfiguration,
    /// Enforced effective build configuration (`Release` on Linux).
    pub effective_configuration: BuildConfiguration,
    /// Enforced target architecture (`arm64`).
    pub target_arch: String,
    /// Enforced target platform (`ios`).
    pub target_platform: String,
    /// Enforced Darwin target triple (`arm64-apple-ios`).
    pub target_triple: String,
    /// Resolved iOS bundle identifier from `ios/Runner.xcodeproj` when available.
    pub bundle_identifier: Option<String>,
    /// Resolved `IPHONEOS_DEPLOYMENT_TARGET` from `ios/Runner.xcodeproj` when available.
    pub deployment_target: Option<String>,
    /// `Flutter` plugin dependencies from `pubspec.yaml`.
    pub plugin_dependencies: Vec<String>,
    /// Whether `ios/Podfile` exists alongside `ios/Runner.xcodeproj`.
    pub has_ios_podfile: bool,
    /// Arguments passed to `flutter assemble` for `release_ios_bundle_flutter_assets`.
    pub flutter_assemble_args: Vec<String>,
    /// Diagnostic note emitted when `Debug` was requested and promoted to `Release`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_only_note: Option<String>,
}

/// Reads and parses `pubspec.yaml` bounded by [`ECOSYSTEM_MANIFEST_BYTES_MAX`].
///
/// # Errors
///
/// Returns [`XdevError`] if the file cannot be read, exceeds size bounds, or fails `YAML` parsing.
pub fn read_flutter_pubspec(path: &Path) -> Result<FlutterPubspec, XdevError> {
    let raw = read_bounded_utf8(path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    parse_flutter_pubspec(&raw)
}

/// Parses `pubspec.yaml` content using a bounded indentation-aware line parser.
///
/// # Errors
///
/// Returns [`XdevError`] when `name:` is missing/empty or line bounds are exceeded.
pub fn parse_flutter_pubspec(yaml: &str) -> Result<FlutterPubspec, XdevError> {
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut has_flutter_sdk = false;
    let mut plugins = BTreeSet::new();
    let mut section = String::new();
    let mut in_flutter_dep = false;

    for (line_no, raw_line) in yaml.lines().enumerate() {
        if line_no >= MANIFEST_LINES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("pubspec.yaml exceeds {MANIFEST_LINES_MAX} lines"),
            ));
        }
        let line = strip_yaml_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len().saturating_sub(line.trim_start().len());
        if indent == 0 {
            in_flutter_dep = false;
            parse_pubspec_top_line(trimmed, &mut section, &mut name, &mut version);
        } else if section == "dependencies" {
            parse_pubspec_dep_line(
                trimmed,
                indent,
                &mut in_flutter_dep,
                &mut has_flutter_sdk,
                &mut plugins,
            );
        }
    }

    let app_name = name.filter(|s| !s.is_empty()).ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            "pubspec.yaml is missing `name:`",
        )
    })?;
    let (build_name, build_number) = split_flutter_version(version.as_deref());
    Ok(FlutterPubspec {
        name: app_name,
        version,
        build_name,
        build_number,
        has_flutter_sdk,
        plugin_dependencies: plugins.into_iter().collect(),
    })
}

fn parse_pubspec_top_line(
    trimmed: &str,
    section: &mut String,
    name: &mut Option<String>,
    version: &mut Option<String>,
) {
    let Some((key, val)) = trimmed.split_once(':') else {
        return;
    };
    let key_trim = key.trim();
    let val_trim = unquote_scalar(val.trim());
    key_trim.clone_into(section);
    if key_trim == "name" && !val_trim.is_empty() {
        *name = Some(val_trim);
    } else if key_trim == "version" && !val_trim.is_empty() {
        *version = Some(val_trim);
    }
}

fn parse_pubspec_dep_line(
    trimmed: &str,
    indent: usize,
    in_flutter_dep: &mut bool,
    has_flutter_sdk: &mut bool,
    plugins: &mut BTreeSet<String>,
) {
    if indent <= 2
        && let Some((key, val)) = trimmed.split_once(':')
    {
        let dep_name = key.trim();
        let dep_val = unquote_scalar(val.trim());
        *in_flutter_dep = dep_name == "flutter";
        if dep_name == "flutter" && dep_val == "flutter" {
            *has_flutter_sdk = true;
        } else if !dep_name.is_empty() && dep_name != "flutter" && dep_name != "cupertino_icons" {
            plugins.insert(dep_name.to_owned());
        }
    } else if *in_flutter_dep
        && let Some((key, val)) = trimmed.split_once(':')
        && key.trim() == "sdk"
        && unquote_scalar(val.trim()) == "flutter"
    {
        *has_flutter_sdk = true;
    }
}

fn split_flutter_version(raw: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(ver) = raw else {
        return (None, None);
    };
    if let Some((name, num)) = ver.split_once('+') {
        (Some(name.to_owned()), Some(num.to_owned()))
    } else {
        (Some(ver.to_owned()), None)
    }
}

/// Validates explicit `Flutter` target constraints: only `arm64`, `ios` device, and `release`.
///
/// # Errors
///
/// Returns [`XdevError`] when a non-`arm64` arch, simulator platform, or non-release mode is forced.
pub fn validate_flutter_device_release_target(
    arch: &str,
    platform: &str,
    mode: &str,
) -> Result<(), XdevError> {
    if !arch.eq_ignore_ascii_case("arm64") {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("Flutter Linux iOS builds only support arm64 (got '{arch}')"),
        ));
    }
    if !platform.eq_ignore_ascii_case("ios") {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("Flutter Linux iOS builds target physical iOS devices only (got '{platform}')"),
        ));
    }
    if !mode.eq_ignore_ascii_case("release") {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("Flutter Linux iOS builds support Release mode only (got '{mode}')"),
        )
        .with_hint("xdev run:ios --configuration Release"));
    }
    Ok(())
}

/// Plans a `Flutter` `arm64` iOS device `Release` build from `pubspec.yaml` and `ios/Runner.xcodeproj`.
///
/// # Errors
///
/// Returns [`XdevError`] when `pubspec.yaml` is missing, malformed, oversized, or lacks `flutter` SDK.
pub fn plan_flutter_build(
    project_dir: &Path,
    requested_configuration: BuildConfiguration,
) -> Result<FlutterBuildPlan, XdevError> {
    plan_flutter_build_for_target(
        project_dir,
        requested_configuration,
        EcosystemIosTarget::DeviceArm64,
    )
}

/// Plans a `Flutter` iOS build targeting either `arm64` device (`Release`) or an iOS Simulator slice
/// (`x86_64` / `arm64` in `Debug` or `Release`).
///
/// # Errors
///
/// Returns [`XdevError`] when `pubspec.yaml` is missing, malformed, oversized, or lacks `flutter` SDK.
pub fn plan_flutter_build_for_target(
    project_dir: &Path,
    requested_configuration: BuildConfiguration,
    target: EcosystemIosTarget,
) -> Result<FlutterBuildPlan, XdevError> {
    let pubspec_path = project_dir.join("pubspec.yaml");
    let pubspec = read_flutter_pubspec(&pubspec_path)?;
    if !pubspec.has_flutter_sdk {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "pubspec.yaml at {} does not declare a `flutter` SDK dependency",
                pubspec_path.display()
            ),
        ));
    }

    let (bundle_identifier, deployment_target) = read_flutter_runner_identity(project_dir);
    let (effective_configuration, target_platform, flutter_assemble_args, release_only_note) =
        build_flutter_target_args(requested_configuration, target);

    Ok(FlutterBuildPlan {
        app_name: pubspec.name,
        pubspec_path,
        build_name: pubspec.build_name,
        build_number: pubspec.build_number,
        requested_configuration,
        effective_configuration,
        target_arch: target.arch().to_owned(),
        target_platform: target_platform.to_owned(),
        target_triple: target.triple().to_owned(),
        bundle_identifier,
        deployment_target,
        plugin_dependencies: pubspec.plugin_dependencies,
        has_ios_podfile: project_dir.join("ios/Podfile").is_file(),
        flutter_assemble_args,
        release_only_note,
    })
}

fn read_flutter_runner_identity(project_dir: &Path) -> (Option<String>, Option<String>) {
    let mut bundle_identifier = None;
    let mut deployment_target = None;
    let runner_pbx = project_dir.join("ios/Runner.xcodeproj/project.pbxproj");
    if runner_pbx.is_file()
        && let Ok(meta) = read_pbxproj(&runner_pbx)
        && let Some(target) = meta.app_targets.first()
    {
        if let Some(cfg) = target
            .configurations
            .get("Release")
            .or_else(|| target.configurations.values().next())
        {
            bundle_identifier.clone_from(&cfg.bundle_identifier);
            deployment_target.clone_from(&cfg.deployment_target);
        }
        if deployment_target.is_none() {
            deployment_target = meta.project_deployment_target;
        }
    }
    (bundle_identifier, deployment_target)
}

fn build_flutter_target_args(
    requested_configuration: BuildConfiguration,
    target: EcosystemIosTarget,
) -> (
    BuildConfiguration,
    &'static str,
    Vec<String>,
    Option<String>,
) {
    if !target.is_simulator() {
        let note = (requested_configuration == BuildConfiguration::Debug).then(|| {
            "Flutter Linux iOS builder enforces arm64 device Release builds (gen_snapshot_arm64)"
                .to_owned()
        });
        let args = vec![
            "assemble".to_owned(),
            "-dTargetPlatform=ios".to_owned(),
            "-dTargetFile=lib/main.dart".to_owned(),
            "-dBuildMode=release".to_owned(),
            "-dIosArchs=arm64".to_owned(),
            "release_ios_bundle_flutter_assets".to_owned(),
        ];
        return (BuildConfiguration::Release, "ios", args, note);
    }

    let mode = match requested_configuration {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let args = vec![
        "assemble".to_owned(),
        "-dTargetPlatform=ios".to_owned(),
        "-dTargetFile=lib/main.dart".to_owned(),
        "-dSdkRoot=iphonesimulator".to_owned(),
        format!("-dBuildMode={mode}"),
        format!("-dIosArchs={}", target.arch()),
        format!("{mode}_ios_bundle_flutter_assets"),
    ];
    (requested_configuration, "ios-simulator", args, None)
}

// ---------------------------------------------------------------------------
// 4. `Kotlin` Multiplatform (`KMP` + `Compose` Multiplatform -> `KmpBuildPlan`)
// ---------------------------------------------------------------------------

/// Parsed `Kotlin` Multiplatform Gradle script metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KmpGradleMetadata {
    /// Path to `build.gradle.kts` or `build.gradle`.
    pub gradle_file: PathBuf,
    /// Gradle module path (for example `:shared` or `:composeApp`).
    pub module_path: String,
    /// Whether the `Kotlin` Multiplatform plugin is declared.
    pub has_kotlin_multiplatform: bool,
    /// Declared Apple iOS targets (`iosArm64`, `iosSimulatorArm64`, `iosX64`).
    pub ios_targets: Vec<String>,
    /// Declared `binaries.framework` base name (defaults to `Shared`).
    pub framework_base_name: String,
    /// Whether `isStatic = true` was declared in `build.gradle*`.
    pub is_static_declared: bool,
    /// Whether `Compose` Multiplatform is configured.
    pub is_compose_multiplatform: bool,
}

/// Framework linking policy for `KMP` Linux `xcframework` builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KmpFrameworkLinkKind {
    /// Dynamic framework (forced for `Compose` Multiplatform to avoid `Skia` `-all_load` duplicates).
    Dynamic,
    /// Static framework matching upstream declaration.
    Static,
}

/// Pure-Rust `KMP` Linux iOS build plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KmpBuildPlan {
    /// Root directory containing `gradlew` or root `build.gradle*`.
    pub gradle_root: PathBuf,
    /// Module Gradle build file declaring iOS targets.
    pub gradle_file: PathBuf,
    /// Gradle module path (for example `:shared`).
    pub module_path: String,
    /// Whether `./gradlew` exists at `gradle_root`.
    pub has_gradlew: bool,
    /// Declared iOS target names (`iosArm64`, `iosSimulatorArm64`, `iosX64`).
    pub ios_targets: Vec<String>,
    /// Target Darwin triple selected for this build.
    pub target_triple: String,
    /// Output framework base name.
    pub framework_name: String,
    /// Whether `Compose` Multiplatform resources and runtime are active.
    pub is_compose_multiplatform: bool,
    /// Framework linking mode (`Dynamic` forced when `Compose` or static conflicts apply).
    pub link_kind: KmpFrameworkLinkKind,
    /// Whether `CADisableMinimumFrameDurationOnPhone` is required in `InfoPlist`.
    pub requires_cadisable_min_frame_duration: bool,
    /// Ordered Gradle tasks to compile `klibs` / link framework.
    pub gradle_tasks: Vec<String>,
    /// Optional `iosApp/` wrapper directory if present.
    pub ios_app_dir: Option<PathBuf>,
}

/// Returns `true` when Gradle script text declares `Kotlin` Multiplatform iOS targets.
#[must_use]
pub fn has_kmp_ios_declarations(text: &str) -> bool {
    has_kmp_plugin_declaration(text) && has_ios_target_declaration(text)
}

fn has_kmp_ios_declarations_with_aliases(text: &str, aliases: &BTreeMap<String, String>) -> bool {
    let has_plugin = has_kmp_plugin_declaration(text)
        || extract_applied_gradle_plugins(text, aliases)
            .iter()
            .any(|p| p == "org.jetbrains.kotlin.multiplatform");
    has_plugin && has_ios_target_declaration(text)
}

fn has_kmp_plugin_declaration(text: &str) -> bool {
    let mut in_block = false;
    for line in text.lines().take(MANIFEST_LINES_MAX) {
        let clean = strip_kotlin_comments(line, &mut in_block);
        let trimmed = clean.trim();
        if trimmed.contains("apply false") {
            continue;
        }
        if trimmed.contains("kotlin(\"multiplatform\")")
            || trimmed.contains("kotlin('multiplatform')")
            || trimmed.contains("org.jetbrains.kotlin.multiplatform")
            || trimmed.contains("kotlinMultiplatform")
            || trimmed.contains("kotlin.multiplatform")
        {
            return true;
        }
    }
    false
}

fn has_ios_target_declaration(text: &str) -> bool {
    text.contains("iosArm64")
        || text.contains("iosSimulatorArm64")
        || text.contains("iosX64")
        || text.contains("ios()")
}

fn has_compose_declarations(text: &str) -> bool {
    text.contains("org.jetbrains.compose")
        || text.contains("jetbrainsCompose")
        || text.contains("composeMultiplatform")
        || text.contains("compose.multiplatform")
        || text.contains("compose.components.resources")
}

/// Parses `build.gradle.kts` / `build.gradle` text for `KMP` iOS targets and `Compose` metadata.
///
/// # Errors
///
/// Returns [`XdevError`] when the Gradle file declares no `KMP` iOS targets.
pub fn parse_kmp_gradle(
    text: &str,
    gradle_file: &Path,
    module_path: &str,
) -> Result<KmpGradleMetadata, XdevError> {
    parse_kmp_gradle_with_context(text, gradle_file, module_path, false, &[], false)
}

fn parse_kmp_gradle_with_context(
    text: &str,
    gradle_file: &Path,
    module_path: &str,
    inherited_kmp: bool,
    inherited_ios_targets: &[String],
    inherited_compose: bool,
) -> Result<KmpGradleMetadata, XdevError> {
    let has_kotlin_multiplatform = inherited_kmp || has_kmp_plugin_declaration(text);
    let mut ios_targets = Vec::new();
    for target in ["iosArm64", "iosSimulatorArm64", "iosX64"] {
        if text.contains(target) {
            ios_targets.push(target.to_owned());
        }
    }
    if ios_targets.is_empty()
        && (text.contains("ios()")
            || text.contains("addIosTargets")
            || text.contains("XCFramework")
            || text.contains("iosTest")
            || text.contains("iosMain"))
    {
        ios_targets.push("iosArm64".to_owned());
        ios_targets.push("iosSimulatorArm64".to_owned());
    }
    if ios_targets.is_empty() {
        ios_targets.extend(inherited_ios_targets.iter().cloned());
    }
    if !has_kotlin_multiplatform || ios_targets.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "Gradle script {} does not declare Kotlin Multiplatform iOS targets",
                gradle_file.display()
            ),
        ));
    }
    let is_compose_multiplatform = inherited_compose || has_compose_declarations(text);
    let is_static_declared = text.contains("isStatic = true") || text.contains("isStatic=true");
    let framework_base_name =
        extract_gradle_framework_base_name(text).unwrap_or_else(|| "Shared".to_owned());

    Ok(KmpGradleMetadata {
        gradle_file: gradle_file.to_path_buf(),
        module_path: module_path.to_owned(),
        has_kotlin_multiplatform,
        ios_targets,
        framework_base_name,
        is_static_declared,
        is_compose_multiplatform,
    })
}

fn extract_gradle_framework_base_name(text: &str) -> Option<String> {
    for line in text.lines().take(MANIFEST_LINES_MAX) {
        let trimmed = line.trim();
        if (trimmed.contains("baseName") || trimmed.contains("frameworkName"))
            && let Some(tok) = extract_quoted_tokens(trimmed).into_iter().next()
            && !tok.is_empty()
        {
            return Some(tok);
        }
    }
    None
}

/// Plans a `KMP` Linux iOS build from `project_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] when no `KMP` Gradle configuration with iOS targets is present.
pub fn plan_kmp_build(
    project_dir: &Path,
    configuration: BuildConfiguration,
) -> Result<KmpBuildPlan, XdevError> {
    plan_kmp_build_for_target(project_dir, configuration, EcosystemIosTarget::DeviceArm64)
}

/// Plans a `KMP` Linux iOS build targeting `target` (`iosArm64`, `iosX64`, or `iosSimulatorArm64`).
///
/// # Errors
///
/// Returns [`XdevError`] when no `KMP` Gradle configuration exists or when an explicit simulator
/// target slice is absent from `build.gradle*`.
pub fn plan_kmp_build_for_target(
    project_dir: &Path,
    configuration: BuildConfiguration,
    target: EcosystemIosTarget,
) -> Result<KmpBuildPlan, XdevError> {
    let Some(cand) = detect_kmp_gradle_candidate(project_dir)? else {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "no Kotlin Multiplatform iOS Gradle build found in {}",
                project_dir.display()
            ),
        ));
    };
    let abs_gradle = project_dir.join(&cand.rel_path);
    let text = read_bounded_utf8(&abs_gradle, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let module_path = gradle_module_path_from_rel(&cand.rel_path);
    let meta = parse_kmp_gradle_with_context(
        &text,
        &abs_gradle,
        &module_path,
        cand.inherited_kmp,
        &cand.inherited_ios_targets,
        cand.inherited_compose,
    )?;

    let cfg_pascal = match configuration {
        BuildConfiguration::Debug => "Debug",
        BuildConfiguration::Release => "Release",
    };
    let prefix = if module_path == ":" {
        String::new()
    } else {
        module_path.clone()
    };
    let (primary_target, target_triple) =
        resolve_kmp_primary_target(&meta.ios_targets, target, &abs_gradle)?;
    let gradle_tasks = vec![
        format!("{prefix}:compileKotlin{primary_target}"),
        format!("{prefix}:link{cfg_pascal}Framework{primary_target}"),
    ];
    let ios_app_dir = ["iosApp", "ios-app", "ios"]
        .into_iter()
        .map(|d| project_dir.join(d))
        .find(|p| p.is_dir());

    let explicit_dynamic = text.contains("isStatic = false") || text.contains("isStatic=false");
    let link_kind = if meta.is_compose_multiplatform || meta.is_static_declared || explicit_dynamic
    {
        KmpFrameworkLinkKind::Dynamic
    } else {
        KmpFrameworkLinkKind::Static
    };

    Ok(KmpBuildPlan {
        gradle_root: project_dir.to_path_buf(),
        gradle_file: abs_gradle,
        module_path,
        has_gradlew: project_dir.join("gradlew").is_file(),
        ios_targets: meta.ios_targets,
        target_triple: target_triple.to_owned(),
        framework_name: meta.framework_base_name,
        is_compose_multiplatform: meta.is_compose_multiplatform,
        link_kind,
        requires_cadisable_min_frame_duration: meta.is_compose_multiplatform,
        gradle_tasks,
        ios_app_dir,
    })
}

fn resolve_kmp_primary_target(
    ios_targets: &[String],
    target: EcosystemIosTarget,
    gradle_file: &Path,
) -> Result<(&'static str, &'static str), XdevError> {
    match target {
        EcosystemIosTarget::DeviceArm64 => {
            if ios_targets.iter().any(|t| t == "iosArm64") {
                Ok(("IosArm64", "arm64-apple-ios"))
            } else {
                Ok(("IosSimulatorArm64", "arm64-apple-ios-simulator"))
            }
        }
        EcosystemIosTarget::SimulatorX86_64 => {
            if ios_targets.iter().any(|t| t == "iosX64") {
                Ok(("IosX64", "x86_64-apple-ios-simulator"))
            } else {
                Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!(
                        "KMP Gradle script {} does not declare `iosX64` target for x86_64 simulator build",
                        gradle_file.display()
                    ),
                )
                .with_hint(
                    "add `iosX64()` inside the `kotlin {}` block in build.gradle.kts, or run `xdev run:ios --simulator --arch arm64` if `iosSimulatorArm64()` is configured",
                ))
            }
        }
        EcosystemIosTarget::SimulatorArm64 => {
            if ios_targets.iter().any(|t| t == "iosSimulatorArm64") {
                Ok(("IosSimulatorArm64", "arm64-apple-ios-simulator"))
            } else {
                Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!(
                        "KMP Gradle script {} does not declare `iosSimulatorArm64` target for arm64 simulator build",
                        gradle_file.display()
                    ),
                )
                .with_hint(
                    "add `iosSimulatorArm64()` inside the `kotlin {}` block in build.gradle.kts, or run `xdev run:ios --simulator --arch x86_64` if `iosX64()` is configured",
                ))
            }
        }
    }
}

fn gradle_module_path_from_rel(rel_gradle: &Path) -> String {
    let Some(parent) = rel_gradle.parent() else {
        return ":".to_owned();
    };
    if parent.as_os_str().is_empty() {
        return ":".to_owned();
    }
    let parts: Vec<String> = parent
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        ":".to_owned()
    } else {
        format!(":{}", parts.join(":"))
    }
}

// ---------------------------------------------------------------------------
// 5. `Rust` iOS (`Tauri` / `Dioxus` / `Bevy` / generic `Cargo` -> `RustIosBuildPlan`)
// ---------------------------------------------------------------------------

/// Parsed `Cargo.toml` subset for `Rust` iOS applications.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RustIosCargoMetadata {
    /// Crate `[package].name`.
    pub package_name: String,
    /// Crate `[package].version`.
    pub version: String,
    /// Detected `Rust` framework flavor.
    pub framework: RustIosFramework,
    /// `[package.metadata.ios].bundle-id` override.
    pub bundle_id: Option<String>,
    /// `[package.metadata.ios].display-name` override.
    pub display_name: Option<String>,
    /// `[package.metadata.ios].min-os` override.
    pub min_os: Option<String>,
    /// `[package.metadata.ios].entry` staticlib symbol.
    pub entry_symbol: Option<String>,
    /// Optional explicit `[package.metadata.ios].scene-adapter` boolean.
    pub scene_adapter_override: Option<bool>,
    /// Asset/resource directories configured under `[package.metadata.ios].resources`.
    pub resources: Vec<String>,
    /// Optional cargo features configured under `[package.metadata.ios].features`.
    pub features: Vec<String>,
    /// Whether `[lib]` declares `staticlib`.
    pub is_staticlib: bool,
    /// Whether `[package.metadata.ios]` was explicitly declared.
    pub has_ios_metadata: bool,
    /// Whether `Cargo.toml` declares a `tauri` dependency.
    pub has_tauri_dependency: bool,
}

/// Pure-Rust build plan for `Rust` iOS (`Tauri`, `Dioxus`, `Bevy`, generic `Cargo`) with Darwin
/// cross-linker environment.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RustIosBuildPlan {
    /// Detected `Rust` iOS framework.
    pub framework: RustIosFramework,
    /// Crate directory containing `Cargo.toml`.
    pub crate_dir: PathBuf,
    /// Path to `Cargo.toml`.
    pub manifest_path: PathBuf,
    /// Cargo package name.
    pub package_name: String,
    /// App display name (`CFBundleDisplayName` / `CFBundleName`).
    pub display_name: String,
    /// Bundle identifier (`CFBundleIdentifier`).
    pub bundle_identifier: String,
    /// App semantic version.
    pub version: String,
    /// Minimum iOS deployment target.
    pub min_ios: String,
    /// Rust target triple (`aarch64-apple-ios` or `aarch64-apple-ios-sim`).
    pub target_triple: String,
    /// Active build configuration.
    pub configuration: BuildConfiguration,
    /// Whether a staticlib wrapper `main()` must be linked (for `Tauri` or explicit `entry`).
    pub needs_staticlib_entry: bool,
    /// Whether the UIKit `UIScene` adapter (`RustSceneAdapter`) should be linked.
    pub needs_scene_adapter: bool,
    /// `UISceneDelegateClassName` value for `InfoPlist` when needed for iOS 27+.
    pub scene_delegate_class: Option<String>,
    /// Resource paths to stage inside the `.app` bundle.
    pub resources: Vec<String>,
    /// Ordered arguments passed to `cargo`.
    pub cargo_args: Vec<String>,
    /// Darwin cross-compile/linker environment variables injected for `cargo`.
    pub darwin_env: BTreeMap<String, String>,
}

/// Returns `true` when `Cargo.toml` mentions iOS targets (`target_os = "ios"` / `aarch64-apple-ios`).
#[must_use]
pub fn has_ios_target_section(toml_text: &str) -> bool {
    toml_text.contains("target_os = \"ios\"")
        || toml_text.contains("target_os=\"ios\"")
        || toml_text.contains("target_os = 'ios'")
        || toml_text.contains("target_os='ios'")
        || toml_text.contains("aarch64-apple-ios")
        || toml_text.contains("x86_64-apple-ios")
}

/// Parses `Cargo.toml` text into [`RustIosCargoMetadata`] using bounded section scanning.
///
/// # Errors
///
/// Returns [`XdevError`] if `[package].name` is absent or line count exceeds bounds.
pub fn parse_rust_ios_cargo_toml(
    toml_text: &str,
    has_tauri_conf: bool,
    has_dioxus_toml: bool,
) -> Result<RustIosCargoMetadata, XdevError> {
    let mut state = CargoTomlParseState::default();
    for (idx, raw_line) in toml_text.lines().enumerate() {
        if idx >= MANIFEST_LINES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("Cargo.toml exceeds {MANIFEST_LINES_MAX} lines"),
            ));
        }
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let hdr = line.trim_start_matches('[').trim_end_matches(']').trim();
            hdr.clone_into(&mut state.section);
            if hdr == "package.metadata.ios" {
                state.has_ios_metadata = true;
            }
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            apply_cargo_toml_kv(&mut state, key.trim(), val.trim());
        }
    }

    let package_name = state
        .package_name
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "Cargo.toml is missing [package].name",
            )
        })?;
    let framework = if has_tauri_conf || state.dep_framework == Some(RustIosFramework::Tauri) {
        RustIosFramework::Tauri
    } else if has_dioxus_toml || state.dep_framework == Some(RustIosFramework::Dioxus) {
        RustIosFramework::Dioxus
    } else {
        state
            .dep_framework
            .unwrap_or(RustIosFramework::GenericCargo)
    };

    Ok(RustIosCargoMetadata {
        package_name,
        version: state.version.unwrap_or_else(|| "0.1.0".to_owned()),
        framework,
        bundle_id: state.bundle_id,
        display_name: state.display_name,
        min_os: state.min_os,
        entry_symbol: state.entry_symbol,
        scene_adapter_override: state.scene_adapter_override,
        resources: state.resources,
        features: state.features,
        is_staticlib: state.is_staticlib,
        has_ios_metadata: state.has_ios_metadata,
        has_tauri_dependency: state.dep_framework == Some(RustIosFramework::Tauri),
    })
}

#[derive(Default)]
struct CargoTomlParseState {
    section: String,
    package_name: Option<String>,
    version: Option<String>,
    bundle_id: Option<String>,
    display_name: Option<String>,
    min_os: Option<String>,
    entry_symbol: Option<String>,
    scene_adapter_override: Option<bool>,
    resources: Vec<String>,
    features: Vec<String>,
    is_staticlib: bool,
    has_ios_metadata: bool,
    dep_framework: Option<RustIosFramework>,
}

fn apply_cargo_toml_kv(state: &mut CargoTomlParseState, key: &str, raw_val: &str) {
    let val = unquote_scalar(raw_val);
    match state.section.as_str() {
        "package" => {
            if key == "name" {
                state.package_name = Some(val);
            } else if key == "version" && !val.contains("workspace") {
                state.version = Some(val);
            }
        }
        "lib" if key == "crate-type" && raw_val.contains("staticlib") => {
            state.is_staticlib = true;
        }
        "package.metadata.ios" => match key {
            "bundle-id" => state.bundle_id = Some(val),
            "display-name" => state.display_name = Some(val),
            "min-os" => state.min_os = Some(val),
            "entry" => state.entry_symbol = Some(val),
            "scene-adapter" => state.scene_adapter_override = parse_toml_bool(&val),
            "resources" => state.resources = extract_quoted_tokens(raw_val),
            "features" => state.features = extract_quoted_tokens(raw_val),
            _ => {}
        },
        sec if sec.ends_with("dependencies") => {
            if key == "tauri" {
                state.dep_framework = Some(RustIosFramework::Tauri);
            } else if key == "dioxus" && state.dep_framework != Some(RustIosFramework::Tauri) {
                state.dep_framework = Some(RustIosFramework::Dioxus);
            } else if key == "bevy" && state.dep_framework.is_none() {
                state.dep_framework = Some(RustIosFramework::Bevy);
            }
        }
        _ => {}
    }
}

fn parse_toml_bool(val: &str) -> Option<bool> {
    if val.eq_ignore_ascii_case("true") {
        Some(true)
    } else if val.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// Plans a `Rust` iOS build (`Tauri`, `Dioxus`, `Bevy`, generic `Cargo`) with Darwin linker env.
///
/// # Errors
///
/// Returns [`XdevError`] when `Cargo.toml` or `tauri.conf.json` cannot be read or parsed.
pub fn plan_rust_ios_build(
    project_dir: &Path,
    configuration: BuildConfiguration,
    is_simulator: bool,
    shim_dir: &Path,
    sdk_root: Option<&Path>,
) -> Result<RustIosBuildPlan, XdevError> {
    let target = if is_simulator {
        EcosystemIosTarget::SimulatorArm64
    } else {
        EcosystemIosTarget::DeviceArm64
    };
    plan_rust_ios_build_for_target(project_dir, configuration, target, shim_dir, sdk_root)
}

/// Plans a `Rust` iOS build (`Tauri`, `Dioxus`, `Bevy`, generic `Cargo`) for an explicit
/// [`EcosystemIosTarget`] (`aarch64-apple-ios`, `x86_64-apple-ios`, or `aarch64-apple-ios-sim`).
///
/// # Errors
///
/// Returns [`XdevError`] when `Cargo.toml` or `tauri.conf.json` cannot be read or parsed.
pub fn plan_rust_ios_build_for_target(
    project_dir: &Path,
    configuration: BuildConfiguration,
    target: EcosystemIosTarget,
    shim_dir: &Path,
    sdk_root: Option<&Path>,
) -> Result<RustIosBuildPlan, XdevError> {
    let (crate_dir, manifest_path, tauri_conf_path) = resolve_rust_crate_paths(project_dir)?;
    let has_dioxus_toml =
        crate_dir.join("Dioxus.toml").is_file() || project_dir.join("Dioxus.toml").is_file();
    let cargo_raw = read_bounded_utf8(&manifest_path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let meta = parse_rust_ios_cargo_toml(&cargo_raw, tauri_conf_path.is_some(), has_dioxus_toml)?;
    let tauri = read_tauri_overrides(tauri_conf_path.as_deref())?;
    let deployment_target = meta
        .min_os
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(tauri.deployment_target.as_deref())
        .unwrap_or("16.0")
        .to_owned();
    let (bundle_identifier, display_name, version) =
        resolve_rust_app_identity(&meta, tauri, &crate_dir, project_dir)?;

    let target_triple = target.rust_triple();
    let needs_staticlib_entry = meta.framework == RustIosFramework::Tauri
        || meta.entry_symbol.is_some()
        || meta.is_staticlib;
    let examples_only = cargo_raw.contains("[[example]]")
        && !cargo_raw.contains("[[bin]]")
        && !cargo_raw.contains("[lib]")
        && !crate_dir.join("src/main.rs").is_file()
        && !crate_dir.join("src/lib.rs").is_file();
    let (needs_scene_adapter, scene_delegate_class) =
        resolve_rust_scene_lifecycle(meta.framework, meta.scene_adapter_override);

    Ok(RustIosBuildPlan {
        framework: meta.framework,
        crate_dir,
        manifest_path,
        package_name: meta.package_name,
        display_name,
        bundle_identifier,
        version,
        min_ios: deployment_target.clone(),
        target_triple: target_triple.to_owned(),
        configuration,
        needs_staticlib_entry,
        needs_scene_adapter,
        scene_delegate_class,
        resources: meta.resources,
        cargo_args: build_rust_cargo_args(
            target_triple,
            configuration,
            needs_staticlib_entry,
            examples_only,
            &meta.features,
            meta.has_tauri_dependency,
        ),
        darwin_env: build_rust_darwin_env(target, shim_dir, sdk_root, deployment_target),
    })
}

fn resolve_rust_app_identity(
    meta: &RustIosCargoMetadata,
    tauri: TauriConfigOverrides,
    crate_dir: &Path,
    project_dir: &Path,
) -> Result<(String, String, String), XdevError> {
    let (dx_name, dx_id) = read_dioxus_overrides(crate_dir, project_dir)?;
    let bundle_identifier = meta
        .bundle_id
        .clone()
        .or(tauri.identifier)
        .or(dx_id)
        .unwrap_or_else(|| format!("com.example.{}", meta.package_name.replace('_', "-")));
    let display_name = meta
        .display_name
        .clone()
        .or(tauri.product_name)
        .or(dx_name)
        .unwrap_or_else(|| meta.package_name.clone());
    let version = if meta.version == "0.1.0" {
        tauri.version.unwrap_or_else(|| meta.version.clone())
    } else {
        meta.version.clone()
    };
    Ok((bundle_identifier, display_name, version))
}

fn resolve_rust_crate_paths(
    project_dir: &Path,
) -> Result<(PathBuf, PathBuf, Option<PathBuf>), XdevError> {
    if let Some(resolved) = resolve_rust_ios_crate(project_dir)? {
        return Ok((resolved.crate_dir, resolved.cargo_toml, resolved.tauri_conf));
    }
    let src_tauri = project_dir.join("src-tauri");
    let src_tauri_cargo = src_tauri.join("Cargo.toml");
    let src_tauri_conf = src_tauri.join("tauri.conf.json");
    if src_tauri_cargo.is_file() {
        let conf = src_tauri_conf.is_file().then_some(src_tauri_conf);
        return Ok((src_tauri, src_tauri_cargo, conf));
    }
    let root_cargo = project_dir.join("Cargo.toml");
    let root_conf = project_dir.join("tauri.conf.json");
    if root_cargo.is_file() {
        let conf = root_conf.is_file().then_some(root_conf);
        return Ok((project_dir.to_path_buf(), root_cargo, conf));
    }
    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "no Cargo.toml or src-tauri/Cargo.toml found in {}",
            project_dir.display()
        ),
    ))
}

#[derive(Default)]
struct TauriConfigOverrides {
    identifier: Option<String>,
    product_name: Option<String>,
    version: Option<String>,
    deployment_target: Option<String>,
}

fn read_tauri_overrides(conf_path: Option<&Path>) -> Result<TauriConfigOverrides, XdevError> {
    let Some(path) = conf_path else {
        return Ok(TauriConfigOverrides::default());
    };
    let text = read_bounded_utf8(path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let val: serde_json::Value = serde_json::from_str(&text).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid JSON in {}: {err}", path.display()),
        )
    })?;
    Ok(TauriConfigOverrides {
        identifier: val
            .get("identifier")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        product_name: val
            .get("productName")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        version: val
            .get("version")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        deployment_target: val
            .pointer("/bundle/iOS/minimumSystemVersion")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    })
}

fn read_dioxus_overrides(
    crate_dir: &Path,
    project_dir: &Path,
) -> Result<(Option<String>, Option<String>), XdevError> {
    for dir in [crate_dir, project_dir] {
        let dx_path = dir.join("Dioxus.toml");
        if dx_path.is_file() {
            let text = read_bounded_utf8(&dx_path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
            return Ok(parse_dioxus_toml_str(&text));
        }
    }
    Ok((None, None))
}

fn parse_dioxus_toml_str(text: &str) -> (Option<String>, Option<String>) {
    let mut section = String::new();
    let mut app_name = None;
    let mut bundle_id = None;
    for line in text.lines().take(MANIFEST_LINES_MAX) {
        let clean = strip_toml_comment(line).trim();
        if clean.starts_with('[') && clean.ends_with(']') {
            clean
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .clone_into(&mut section);
        } else if let Some((k, v)) = clean.split_once('=') {
            let val = unquote_scalar(v.trim());
            if section == "application" && k.trim() == "name" {
                app_name = Some(val);
            } else if section == "bundle" && k.trim() == "identifier" {
                bundle_id = Some(val);
            }
        }
    }
    (app_name, bundle_id)
}

fn resolve_rust_scene_lifecycle(
    framework: RustIosFramework,
    override_flag: Option<bool>,
) -> (bool, Option<String>) {
    if let Some(force) = override_flag {
        return (force, force.then(|| "RustSceneAdapter".to_owned()));
    }
    match framework {
        RustIosFramework::Tauri => (false, Some("TaoSceneDelegate".to_owned())),
        RustIosFramework::Bevy | RustIosFramework::Dioxus => {
            (true, Some("RustSceneAdapter".to_owned()))
        }
        RustIosFramework::GenericCargo => (false, None),
    }
}

fn build_rust_cargo_args(
    target_triple: &str,
    configuration: BuildConfiguration,
    needs_staticlib_entry: bool,
    examples_only: bool,
    features: &[String],
    has_tauri_dependency: bool,
) -> Vec<String> {
    let mut args = if needs_staticlib_entry {
        vec![
            "rustc".to_owned(),
            "--target".to_owned(),
            target_triple.to_owned(),
            "--crate-type".to_owned(),
            "staticlib".to_owned(),
        ]
    } else if examples_only {
        vec![
            "build".to_owned(),
            "--examples".to_owned(),
            "--target".to_owned(),
            target_triple.to_owned(),
        ]
    } else {
        vec![
            "build".to_owned(),
            "--target".to_owned(),
            target_triple.to_owned(),
        ]
    };
    if configuration == BuildConfiguration::Release {
        args.push("--release".to_owned());
    }
    let mut all_features = features.to_vec();
    if configuration == BuildConfiguration::Release
        && has_tauri_dependency
        && !all_features.iter().any(|f| f == "tauri/custom-protocol")
    {
        all_features.push("tauri/custom-protocol".to_owned());
    }
    if !all_features.is_empty() {
        args.push("--features".to_owned());
        args.push(all_features.join(","));
    }
    args
}

fn build_rust_darwin_env(
    target: EcosystemIosTarget,
    shim_dir: &Path,
    sdk_root: Option<&Path>,
    deployment_target: String,
) -> BTreeMap<String, String> {
    let rust_triple = target.rust_triple();
    let clang_triple = target.triple();
    let upper = rust_triple.to_ascii_uppercase().replace('-', "_");
    let under = rust_triple.replace('-', "_");
    let cc_shim = shim_dir
        .join(format!("{rust_triple}-cc"))
        .to_string_lossy()
        .into_owned();
    let default_sdk = if target.is_simulator() {
        "/path/to/iPhoneSimulator.sdk"
    } else {
        "/path/to/iPhoneOS.sdk"
    };
    let sdk_str = sdk_root.map_or_else(
        || default_sdk.to_owned(),
        |p| p.to_string_lossy().into_owned(),
    );
    let mut env = BTreeMap::new();
    // Without a deployment target ld64.lld defaults to LC_VERSION_MIN_IPHONEOS 10.0,
    // which lacks the device/simulator platform recorded by LC_BUILD_VERSION.
    env.insert("IPHONEOS_DEPLOYMENT_TARGET".to_owned(), deployment_target);
    env.insert(format!("CARGO_TARGET_{upper}_LINKER"), cc_shim.clone());
    env.insert(format!("CC_{under}"), cc_shim.clone());
    env.insert(format!("CXX_{under}"), cc_shim);
    env.insert(format!("AR_{under}"), "llvm-ar".to_owned());
    env.insert(format!("CFLAGS_{under}"), format!("-isysroot {sdk_str}"));
    env.insert(format!("CXXFLAGS_{under}"), format!("-isysroot {sdk_str}"));
    env.insert(
        format!("BINDGEN_EXTRA_CLANG_ARGS_{under}"),
        format!("--target={clang_triple} -isysroot {sdk_str}"),
    );
    env.insert("SDKROOT".to_owned(), sdk_str);
    env
}

// ---------------------------------------------------------------------------
// 6. `.NET` for `iOS` (`*.csproj` `net*-ios` + `NativeAOT` `PublishAot=true` gate)
// ---------------------------------------------------------------------------

/// Parsed `.csproj` metadata for `.NET` iOS applications.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DotnetCsprojMetadata {
    /// Path to the `.csproj` file.
    pub csproj_path: PathBuf,
    /// All target frameworks declared in `<TargetFramework>` / `<TargetFrameworks>`.
    pub target_frameworks: Vec<String>,
    /// Selected `net*-ios` target framework moniker.
    pub ios_tfm: String,
    /// Whether `<PublishAot>true</PublishAot>` is explicitly enabled (`NativeAOT`).
    pub publish_aot: bool,
    /// Whether `<UseMaui>true</UseMaui>` is enabled.
    pub is_maui: bool,
    /// Optional `<ApplicationId>`.
    pub application_id: Option<String>,
    /// Optional `<ApplicationTitle>`.
    pub application_title: Option<String>,
    /// Optional `<AssemblyName>`.
    pub assembly_name: Option<String>,
    /// Optional `<SupportedOSPlatformVersion>`.
    pub min_os_version: Option<String>,
}

/// Pure-Rust build plan for `.NET` iOS (`NativeAOT` enforced).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DotnetIosBuildPlan {
    /// Path to `.csproj`.
    pub csproj_path: PathBuf,
    /// Selected `net*-ios` target framework moniker.
    pub target_framework: String,
    /// `.NET` runtime identifier (`ios-arm64` or `iossimulator-arm64`).
    pub runtime_identifier: String,
    /// Active build configuration (`Debug` or `Release`).
    pub configuration: BuildConfiguration,
    /// Whether `<PublishAot>true</PublishAot>` is enabled (`NativeAOT` required for Linux builds).
    pub publish_aot: bool,
    /// Whether `.NET MAUI` is enabled.
    pub is_maui: bool,
    /// Optional `<ApplicationId>`.
    pub application_id: Option<String>,
    /// Optional `<ApplicationTitle>`.
    pub application_title: Option<String>,
    /// Optional minimum iOS OS version.
    pub min_os_version: Option<String>,
    /// Ordered arguments passed to `dotnet`.
    pub dotnet_args: Vec<String>,
    /// Environment overrides for isolated Linux `.NET` iOS builds.
    pub shim_env: BTreeMap<String, String>,
}

/// Extracts the first `net*-ios` target framework moniker from `.csproj` XML text.
#[must_use]
pub fn extract_dotnet_ios_tfm(xml_text: &str) -> Option<String> {
    for tag in ["TargetFramework", "TargetFrameworks"] {
        for (_, raw) in extract_all_xml_element_texts(xml_text, tag) {
            if let Some(found) = first_ios_tfm_in_semicolon_list(&raw) {
                return Some(found);
            }
        }
    }
    None
}

fn first_ios_tfm_in_semicolon_list(raw: &str) -> Option<String> {
    for item in raw.split(';') {
        let tfm = item.trim();
        if tfm.starts_with("net")
            && tfm.ends_with("-ios")
            && tfm.chars().nth(3).is_some_and(|c| c.is_ascii_digit())
        {
            return Some(tfm.to_owned());
        }
    }
    None
}

fn extract_dotnet_ios_tfm_resolved(
    xml_text: &str,
    csproj_path: &Path,
    props: &BTreeMap<String, String>,
) -> Option<String> {
    let mut saw_ios_prop_expr = false;
    for tag in ["TargetFramework", "TargetFrameworks"] {
        for (_, raw) in extract_all_xml_element_texts(xml_text, tag) {
            let expanded = expand_msbuild_properties(&raw, props);
            if let Some(found) = first_ios_tfm_in_semicolon_list(&expanded) {
                return Some(found);
            }
            if raw.contains("$(") && raw.to_ascii_lowercase().contains("ios") {
                saw_ios_prop_expr = true;
            }
        }
    }
    if saw_ios_prop_expr && csproj_has_ios_signals(xml_text, csproj_path) {
        return Some("net10.0-ios".to_owned());
    }
    None
}

fn csproj_has_ios_signals(xml_text: &str, csproj_path: &Path) -> bool {
    if csproj_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().contains(".ios."))
    {
        return true;
    }
    if let Some(dir) = csproj_path.parent() {
        let plist = dir.join("Info.plist");
        if plist.is_file()
            && let Ok(plist_text) = read_bounded_utf8(&plist, ECOSYSTEM_MANIFEST_BYTES_MAX)
            && (plist_text.contains("LSRequiresIPhoneOS") || plist_text.contains("UIDeviceFamily"))
        {
            return true;
        }
    }
    extract_all_xml_element_texts(xml_text, "SupportedOSPlatformVersion")
        .iter()
        .any(|(attrs, val)| {
            attrs.to_ascii_lowercase().contains("ios") || val.to_ascii_lowercase().contains("ios")
        })
}

fn collect_msbuild_properties(csproj_path: &Path) -> BTreeMap<String, String> {
    let mut props = BTreeMap::new();
    let mut props_files = Vec::new();
    let mut cursor = csproj_path.parent();
    for _ in 0..4 {
        let Some(dir) = cursor else {
            break;
        };
        for name in ["Directory.Build.props", "Directory.Build.targets"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                props_files.push(candidate);
            }
        }
        cursor = dir.parent();
    }
    // Apply outer directory props first so inner Directory.Build.props overrides cleanly.
    props_files.reverse();
    let mut visited = BTreeSet::new();
    for file in props_files {
        load_msbuild_props_file(&file, 0, &mut visited, &mut props);
    }
    props
}

fn load_msbuild_props_file(
    path: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    props: &mut BTreeMap<String, String>,
) {
    if depth > 3 || visited.len() >= 16 || !visited.insert(path.to_path_buf()) {
        return;
    }
    let Ok(xml) = read_bounded_utf8(path, ECOSYSTEM_MANIFEST_BYTES_MAX) else {
        return;
    };
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    for import_rel in extract_msbuild_imports(&xml) {
        let slash_rel = import_rel.replace('\\', "/");
        let normalized = if let Some(after) = slash_rel.strip_prefix("$(MSBuildThisFileDirectory)")
        {
            after.trim_start_matches('/')
        } else if slash_rel.starts_with('/') {
            continue;
        } else {
            slash_rel.as_str()
        };
        if normalized.is_empty() || normalized.contains("$(") {
            continue;
        }
        let target = base_dir.join(normalized);
        if target.is_file() {
            load_msbuild_props_file(&target, depth + 1, visited, props);
        }
    }
    extract_property_group_entries(&xml, props);
}

fn extract_msbuild_imports(xml: &str) -> Vec<String> {
    let mut imports = Vec::new();
    let mut idx = 0usize;
    while let Some(off) = xml.get(idx..).and_then(|s| s.find("<Import")) {
        let start = idx + off;
        let Some(end_off) = xml.get(start..).and_then(|s| s.find('>')) else {
            break;
        };
        if let Some(tag) = xml.get(start..start + end_off + 1)
            && let Some(proj) = extract_xml_attr(tag, "Project")
        {
            imports.push(proj);
        }
        idx = start + end_off + 1;
        if imports.len() >= 32 {
            break;
        }
    }
    imports
}

fn extract_property_group_entries(xml: &str, props: &mut BTreeMap<String, String>) {
    for (_, block) in extract_all_xml_element_texts(xml, "PropertyGroup") {
        let mut idx = 0usize;
        while let Some(lt_off) = block.get(idx..).and_then(|s| s.find('<')) {
            let lt = idx + lt_off;
            if block.get(lt..).is_some_and(|s| s.starts_with("<!--")) {
                if let Some(end) = block.get(lt + 4..).and_then(|s| s.find("-->")) {
                    idx = lt + 4 + end + 3;
                    continue;
                }
                break;
            }
            let Some(gt_off) = block.get(lt + 1..).and_then(|s| s.find('>')) else {
                break;
            };
            let header = block.get(lt + 1..lt + 1 + gt_off).unwrap_or("").trim();
            let after = lt + 1 + gt_off + 1;
            idx = after;
            let tag_name = header.split_whitespace().next().unwrap_or("");
            if header.ends_with('/') || tag_name.is_empty() || tag_name.starts_with('/') {
                continue;
            }
            let close = format!("</{tag_name}>");
            if let Some(end_off) = block.get(after..).and_then(|s| s.find(&close))
                && let Some(raw_val) = block.get(after..after + end_off)
            {
                let trimmed = raw_val.trim();
                if !trimmed.is_empty() && !trimmed.contains('<') {
                    let expanded = expand_msbuild_properties(trimmed, props);
                    props.insert(tag_name.to_owned(), expanded);
                }
                idx = after + end_off + close.len();
            }
        }
    }
}

fn expand_msbuild_properties(raw: &str, props: &BTreeMap<String, String>) -> String {
    let mut current = raw.to_owned();
    for _ in 0..8 {
        let Some(open) = current.find("$(") else {
            break;
        };
        let Some(close_off) = current.get(open + 2..).and_then(|s| s.find(')')) else {
            break;
        };
        let key = current.get(open + 2..open + 2 + close_off).unwrap_or("");
        let Some(val) = props.get(key) else {
            break;
        };
        let prefix = current.get(..open).unwrap_or("");
        let suffix = current.get(open + 2 + close_off + 1..).unwrap_or("");
        current = format!("{prefix}{val}{suffix}");
    }
    current
}

/// Parses `.csproj` XML text into [`DotnetCsprojMetadata`].
///
/// # Errors
///
/// Returns [`XdevError`] when the `.csproj` lacks a `net*-ios` target framework moniker.
pub fn parse_dotnet_csproj(
    xml_text: &str,
    csproj_path: &Path,
) -> Result<DotnetCsprojMetadata, XdevError> {
    parse_dotnet_csproj_with_props(xml_text, csproj_path, &BTreeMap::new())
}

fn parse_dotnet_csproj_with_props(
    xml_text: &str,
    csproj_path: &Path,
    props: &BTreeMap<String, String>,
) -> Result<DotnetCsprojMetadata, XdevError> {
    let mut target_frameworks = Vec::new();
    for tag in ["TargetFramework", "TargetFrameworks"] {
        for (_, raw) in extract_all_xml_element_texts(xml_text, tag) {
            let expanded = expand_msbuild_properties(&raw, props);
            for item in expanded.split(';') {
                let clean = item.trim();
                if !clean.is_empty() && !clean.starts_with("$(") {
                    target_frameworks.push(clean.to_owned());
                }
            }
        }
    }
    let ios_tfm =
        extract_dotnet_ios_tfm_resolved(xml_text, csproj_path, props).ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "{} does not declare a net*-ios TargetFramework",
                    csproj_path.display()
                ),
            )
        })?;
    if !target_frameworks.iter().any(|t| t == &ios_tfm) {
        target_frameworks.push(ios_tfm.clone());
    }

    let publish_aot = extract_xml_element_text(xml_text, "PublishAot")
        .or_else(|| props.get("PublishAot").cloned())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let is_maui = extract_xml_element_text(xml_text, "UseMaui")
        .or_else(|| props.get("UseMaui").cloned())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let min_os_version = extract_ios_min_os_version(xml_text, props);

    Ok(DotnetCsprojMetadata {
        csproj_path: csproj_path.to_path_buf(),
        target_frameworks,
        ios_tfm,
        publish_aot,
        is_maui,
        application_id: extract_xml_element_text(xml_text, "ApplicationId")
            .map(|v| expand_msbuild_properties(&v, props)),
        application_title: extract_xml_element_text(xml_text, "ApplicationTitle")
            .map(|v| expand_msbuild_properties(&v, props)),
        assembly_name: extract_xml_element_text(xml_text, "AssemblyName")
            .map(|v| expand_msbuild_properties(&v, props)),
        min_os_version,
    })
}

fn extract_ios_min_os_version(xml_text: &str, props: &BTreeMap<String, String>) -> Option<String> {
    let entries = extract_all_xml_element_texts(xml_text, "SupportedOSPlatformVersion");
    let chosen = entries
        .iter()
        .find(|(attrs, _)| attrs.to_ascii_lowercase().contains("ios"))
        .or_else(|| entries.first())?;
    let expanded = expand_msbuild_properties(&chosen.1, props);
    (!expanded.starts_with("$(")).then_some(expanded)
}

/// Inspects a `.NET` for `iOS` project read-only without enforcing `PublishAot=true` upfront.
///
/// Used by `xdev plan` so upstream `.csproj` manifests can be inspected even before `PublishAot` is
/// added, while actual Linux builds via [`plan_dotnet_ios_build`] continue enforcing `PublishAot`.
///
/// # Errors
///
/// Returns [`XdevError`] when no `net*-ios` `.csproj` exists or reading/parsing fails.
pub fn inspect_dotnet_ios_plan(
    project_dir: &Path,
    configuration: BuildConfiguration,
    is_simulator: bool,
    xcode_stub_dir: &Path,
) -> Result<DotnetIosBuildPlan, XdevError> {
    let target = if is_simulator {
        EcosystemIosTarget::SimulatorArm64
    } else {
        EcosystemIosTarget::DeviceArm64
    };
    inspect_dotnet_ios_plan_for_target(project_dir, configuration, target, xcode_stub_dir)
}

/// Inspects a `.NET` for `iOS` project read-only for an explicit [`EcosystemIosTarget`] without
/// enforcing `PublishAot=true` upfront.
///
/// # Errors
///
/// Returns [`XdevError`] when no `net*-ios` `.csproj` exists or reading/parsing fails.
pub fn inspect_dotnet_ios_plan_for_target(
    project_dir: &Path,
    configuration: BuildConfiguration,
    target: EcosystemIosTarget,
    xcode_stub_dir: &Path,
) -> Result<DotnetIosBuildPlan, XdevError> {
    build_dotnet_ios_plan_internal(project_dir, configuration, target, xcode_stub_dir, false)
}

/// Open the iOS project for editing without interpolating untrusted manifest paths.
pub const ENABLE_NATIVE_AOT: &str = "find . -maxdepth 3 -name '*.csproj' -exec vi {} + # set <PublishAot>true</PublishAot> in the iOS PropertyGroup";

/// Plans a `.NET` for `iOS` Linux build, strictly enforcing `PublishAot=true` (`NativeAOT`).
///
/// # Errors
///
/// Returns [`XdevError`] when no `net*-ios` `.csproj` exists or `<PublishAot>true</PublishAot>` is
/// missing (Mono's iOS AOT cross-compiler is macOS-only, so Linux requires `NativeAOT`).
pub fn plan_dotnet_ios_build(
    project_dir: &Path,
    configuration: BuildConfiguration,
    is_simulator: bool,
    xcode_stub_dir: &Path,
) -> Result<DotnetIosBuildPlan, XdevError> {
    let target = if is_simulator {
        EcosystemIosTarget::SimulatorArm64
    } else {
        EcosystemIosTarget::DeviceArm64
    };
    plan_dotnet_ios_build_for_target(project_dir, configuration, target, xcode_stub_dir)
}

/// Plans a `.NET` for `iOS` Linux build for an explicit [`EcosystemIosTarget`] (`ios-arm64`,
/// `iossimulator-x64`, or `iossimulator-arm64`), strictly enforcing `PublishAot=true`.
///
/// # Errors
///
/// Returns [`XdevError`] when no `net*-ios` `.csproj` exists or `<PublishAot>true</PublishAot>` is
/// missing.
pub fn plan_dotnet_ios_build_for_target(
    project_dir: &Path,
    configuration: BuildConfiguration,
    target: EcosystemIosTarget,
    xcode_stub_dir: &Path,
) -> Result<DotnetIosBuildPlan, XdevError> {
    build_dotnet_ios_plan_internal(project_dir, configuration, target, xcode_stub_dir, true)
}

fn build_dotnet_ios_plan_internal(
    project_dir: &Path,
    configuration: BuildConfiguration,
    target: EcosystemIosTarget,
    xcode_stub_dir: &Path,
    require_publish_aot: bool,
) -> Result<DotnetIosBuildPlan, XdevError> {
    let Some(rel_csproj) = detect_dotnet_ios_csproj(project_dir)? else {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("no net*-ios .csproj found in {}", project_dir.display()),
        ));
    };
    let abs_csproj = project_dir.join(&rel_csproj);
    let xml = read_bounded_utf8(&abs_csproj, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let props = collect_msbuild_properties(&abs_csproj);
    let meta = parse_dotnet_csproj_with_props(&xml, &abs_csproj, &props)?;
    if require_publish_aot && !meta.publish_aot {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                ".NET iOS project {} is missing <PublishAot>true</PublishAot> (NativeAOT is required on Linux)",
                rel_csproj.display()
            ),
        )
        .with_hint(ENABLE_NATIVE_AOT));
    }

    let rid = target.dotnet_rid();
    let is_simulator = target.is_simulator();
    let dotnet_args = build_dotnet_args(
        &abs_csproj,
        &meta.ios_tfm,
        configuration,
        rid,
        is_simulator,
        xcode_stub_dir,
    );
    let shim_env = BTreeMap::from([
        ("DOTNET_CLI_TELEMETRY_OPTOUT".to_owned(), "1".to_owned()),
        ("DOTNET_NOLOGO".to_owned(), "1".to_owned()),
        ("MSBUILDDISABLENODEREUSE".to_owned(), "1".to_owned()),
    ]);

    Ok(DotnetIosBuildPlan {
        csproj_path: abs_csproj,
        target_framework: meta.ios_tfm,
        runtime_identifier: rid.to_owned(),
        configuration,
        publish_aot: meta.publish_aot,
        is_maui: meta.is_maui,
        application_id: meta.application_id,
        application_title: meta.application_title,
        min_os_version: meta.min_os_version,
        dotnet_args,
        shim_env,
    })
}

fn build_dotnet_args(
    abs_csproj: &Path,
    ios_tfm: &str,
    configuration: BuildConfiguration,
    rid: &str,
    is_simulator: bool,
    xcode_stub_dir: &Path,
) -> Vec<String> {
    let cfg = match configuration {
        BuildConfiguration::Debug => "Debug",
        BuildConfiguration::Release => "Release",
    };
    let mut args = vec![
        "build".to_owned(),
        abs_csproj.to_string_lossy().into_owned(),
        "-c".to_owned(),
        cfg.to_owned(),
        "-r".to_owned(),
        rid.to_owned(),
        "-nodeReuse:false".to_owned(),
        format!("-p:TargetFramework={ios_tfm}"),
        "-p:PublishAot=true".to_owned(),
        "-p:_IsPublishing=true".to_owned(),
        format!("-p:XcodeLocation={}", xcode_stub_dir.display()),
    ];
    if !is_simulator {
        args.push("-p:EnableCodeSigning=false".to_owned());
    }
    args
}

fn extract_xml_element_text(xml: &str, tag: &str) -> Option<String> {
    extract_all_xml_element_texts(xml, tag)
        .into_iter()
        .map(|(_, text)| text)
        .next()
}

fn extract_all_xml_element_texts(xml: &str, tag: &str) -> Vec<(String, String)> {
    let mut results = Vec::new();
    let needle = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut idx = 0usize;

    while idx < xml.len() && results.len() < 256 {
        let Some(hit_off) = xml.get(idx..).and_then(|s| s.find(&needle)) else {
            break;
        };
        let lt = idx + hit_off;
        if let Some(comment_end) = skip_if_xml_comment_before(xml, idx, lt) {
            idx = comment_end;
            continue;
        }
        let after_tag = lt + needle.len();
        let next_ch = xml.get(after_tag..).and_then(|s| s.chars().next());
        if !matches!(next_ch, Some('>' | ' ' | '\t' | '\r' | '\n')) {
            idx = after_tag;
            continue;
        }
        let Some(gt_off) = xml.get(after_tag..).and_then(|s| s.find('>')) else {
            break;
        };
        let attrs = xml.get(after_tag..after_tag + gt_off).unwrap_or("").trim();
        let content_start = after_tag + gt_off + 1;
        if attrs.ends_with('/') {
            idx = content_start;
            continue;
        }
        let Some(end_off) = xml.get(content_start..).and_then(|s| s.find(&close)) else {
            idx = content_start;
            continue;
        };
        let val = xml
            .get(content_start..content_start + end_off)
            .unwrap_or("")
            .trim();
        if !val.is_empty() {
            results.push((attrs.to_owned(), val.to_owned()));
        }
        idx = content_start + end_off + close.len();
    }
    results
}

fn skip_if_xml_comment_before(xml: &str, start: usize, target: usize) -> Option<usize> {
    let slice = xml.get(start..target)?;
    let c_off = slice.rfind("<!--")?;
    let c_abs = start + c_off;
    let close_rel = xml.get(c_abs + 4..).and_then(|s| s.find("-->"))?;
    let close_abs = c_abs + 4 + close_rel + 3;
    (close_abs > target).then_some(close_abs)
}

// ---------------------------------------------------------------------------
// 7. `CocoaPods`, `Carthage`, `Fastlane`, and `Bazel` `rules_apple` refusal
// ---------------------------------------------------------------------------

/// Pure-Rust plan for `CocoaPods` execution using isolated Linux shims.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CocoaPodsPlan {
    /// Path to the discovered `Podfile`.
    pub podfile_path: PathBuf,
    /// Working directory containing `Podfile`.
    pub working_dir: PathBuf,
    /// Declared `platform :ios, '<ver>'`.
    pub platform_version: Option<String>,
    /// Declared `target '<name>'` entries.
    pub targets: Vec<String>,
    /// Declared `pod '<name>'` dependencies.
    pub pods: Vec<String>,
    /// Whether `use_frameworks!` was detected.
    pub uses_frameworks: bool,
    /// Isolated shim directory under `.xdev/build/shims/`.
    pub shim_dir: PathBuf,
    /// Shim executables materialized in `shim_dir`.
    pub shim_tools: Vec<String>,
    /// Arguments passed to `pod`.
    pub pod_args: Vec<String>,
}

/// Parses `Podfile` text into a [`CocoaPodsPlan`].
///
/// # Errors
///
/// Returns [`XdevError`] when `Podfile` exceeds line bounds.
pub fn parse_podfile(
    text: &str,
    podfile_path: &Path,
    shim_dir: &Path,
) -> Result<CocoaPodsPlan, XdevError> {
    let mut platform_version = None;
    let mut targets = BTreeSet::new();
    let mut pods = BTreeSet::new();
    let mut uses_frameworks = false;

    for (idx, raw_line) in text.lines().enumerate() {
        if idx >= MANIFEST_LINES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("Podfile exceeds {MANIFEST_LINES_MAX} lines"),
            ));
        }
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("use_frameworks!") {
            uses_frameworks = true;
        } else if line.starts_with("platform") && line.contains(":ios") {
            if let Some(ver) = extract_quoted_tokens(line)
                .into_iter()
                .find(|tok| tok.chars().next().is_some_and(|c| c.is_ascii_digit()))
            {
                platform_version = Some(ver);
            }
        } else if line.starts_with("target") {
            if let Some(name) = extract_quoted_tokens(line).into_iter().next() {
                targets.insert(name);
            }
        } else if (line.starts_with("pod ") || line.starts_with("pod("))
            && let Some(name) = extract_quoted_tokens(line).into_iter().next()
        {
            pods.insert(name);
        }
    }

    let working_dir = podfile_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    Ok(CocoaPodsPlan {
        podfile_path: podfile_path.to_path_buf(),
        working_dir,
        platform_version,
        targets: targets.into_iter().collect(),
        pods: pods.into_iter().collect(),
        uses_frameworks,
        shim_dir: shim_dir.to_path_buf(),
        shim_tools: vec![
            "xcrun".to_owned(),
            "xcodebuild".to_owned(),
            "plutil".to_owned(),
            "codesign".to_owned(),
            "ditto".to_owned(),
        ],
        pod_args: vec!["install".to_owned()],
    })
}

/// One `pod '<name>'` declaration inside a `Podfile` `target '...' do` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodfilePodDep {
    /// Declared pod name, possibly including a subspec (e.g. `OpenSSL-Universal`).
    pub name: String,
    /// Version constraint strings before any Ruby symbol options.
    pub requirements: Vec<String>,
    /// Ruby control flow may disable this declaration. xdev does not evaluate the Podfile.
    pub conditional: bool,
}

/// Parses `pod '<name>'` declarations scoped to each `target '...' do` block in a `Podfile`.
///
/// Tracks nested Ruby blocks (`def`, `if`, `unless`, `case`, `begin`, `class`, `module`, `while`,
/// `until`, `for`, and trailing `do` blocks) so `post_install` or conditional blocks do not close
/// an enclosing `target` block prematurely. Local `:path` / `path:` pods are omitted.
///
/// # Errors
///
/// Returns [`XdevError`] when `Podfile` exceeds line bounds.
pub fn parse_podfile_target_pods(
    text: &str,
) -> Result<BTreeMap<String, Vec<PodfilePodDep>>, XdevError> {
    let mut result: BTreeMap<String, Vec<PodfilePodDep>> = BTreeMap::new();
    let mut block_stack: Vec<Option<String>> = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        if idx >= MANIFEST_LINES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("Podfile exceeds {MANIFEST_LINES_MAX} lines"),
            ));
        }
        let stmt = strip_ruby_comment(raw_line).trim();
        if stmt.is_empty() {
            continue;
        }
        if let Some(target_name) = parse_podfile_target_header(stmt) {
            if !ends_with_ruby_end(stmt) {
                block_stack.push(Some(target_name));
            }
        } else if is_ruby_end_line(stmt) {
            block_stack.pop();
        } else if opens_non_target_ruby_block(stmt) && !ends_with_ruby_end(stmt) {
            block_stack.push(None);
        } else if let Some(target_name) = block_stack.iter().rev().find_map(Option::as_deref)
            && let Some(mut dep) = parse_podfile_pod_dep(stmt)
        {
            dep.conditional |= block_stack.contains(&None);
            let target_deps = result.entry(target_name.to_owned()).or_default();
            if let Some(existing) = target_deps.iter_mut().find(|item| item.name == dep.name) {
                if existing.conditional && !dep.conditional {
                    *existing = dep;
                }
            } else {
                target_deps.push(dep);
            }
        }
    }
    Ok(result)
}

fn strip_ruby_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('"') if ch == '\\' => escaped = true,
            Some(q) if ch == q => quote = None,
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == '#' => return line.get(..idx).unwrap_or(line),
            _ => {}
        }
    }
    line
}

fn parse_podfile_target_header(stmt: &str) -> Option<String> {
    if !(stmt.starts_with("target ") || stmt.starts_with("target(")) {
        return None;
    }
    extract_quoted_tokens(stmt)
        .into_iter()
        .find(|tok| !tok.is_empty())
}

fn is_ruby_end_line(stmt: &str) -> bool {
    stmt == "end"
        || stmt
            .strip_prefix("end")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace() || c == ';'))
}

fn ends_with_ruby_end(stmt: &str) -> bool {
    stmt == "end" || stmt.ends_with(" end") || stmt.ends_with(";end") || stmt.ends_with("; end")
}

fn opens_non_target_ruby_block(stmt: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "def", "if", "unless", "case", "begin", "class", "module", "while", "until", "for",
    ];
    let starts_block = KEYWORDS.iter().any(|kw| {
        stmt.strip_prefix(kw).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '(')
        })
    });
    starts_block || ends_with_do_block(stmt)
}

fn ends_with_do_block(stmt: &str) -> bool {
    if stmt == "do" {
        return true;
    }
    let Some((_, tail)) = stmt.rsplit_once(" do") else {
        return false;
    };
    let tail = tail.trim();
    tail.is_empty() || (tail.starts_with('|') && tail.ends_with('|'))
}

fn parse_podfile_pod_dep(stmt: &str) -> Option<PodfilePodDep> {
    if !(stmt.starts_with("pod ") || stmt.starts_with("pod(")) {
        return None;
    }
    let split = first_unquoted_colon(stmt);
    let prefix = split.map_or(stmt, |idx| stmt.get(..idx).unwrap_or(stmt));
    if let Some(idx) = split {
        let options = stmt.get(idx..).unwrap_or_default();
        if options.contains(":path") || options.contains("path:") {
            return None;
        }
    }
    let mut tokens = extract_quoted_tokens(prefix).into_iter();
    let name = tokens.next()?.trim().to_owned();
    if name.is_empty() {
        return None;
    }
    let requirements = tokens
        .map(|req| req.trim().to_owned())
        .filter(|req| !req.is_empty())
        .collect();
    let conditional = stmt.split_ascii_whitespace().any(|word| {
        matches!(word, "if" | "unless") || word.starts_with("if(") || word.starts_with("unless(")
    });
    Some(PodfilePodDep {
        name,
        requirements,
        conditional,
    })
}

fn first_unquoted_colon(stmt: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in stmt.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('"') if ch == '\\' => escaped = true,
            Some(q) if ch == q => quote = None,
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == ':' => return Some(idx),
            _ => {}
        }
    }
    None
}

/// Plans `CocoaPods` execution from `project_dir` (`Podfile`, `ios/Podfile`, or `ios/App/Podfile`).
///
/// # Errors
///
/// Returns [`XdevError`] when no `Podfile` is found or reading fails.
pub fn plan_cocoapods(project_dir: &Path, shim_dir: &Path) -> Result<CocoaPodsPlan, XdevError> {
    let podfile = [
        project_dir.join("Podfile"),
        project_dir.join("ios/Podfile"),
        project_dir.join("ios/App/Podfile"),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "no Podfile, ios/Podfile, or ios/App/Podfile found in {}",
                project_dir.display()
            ),
        )
    })?;
    let text = read_bounded_utf8(&podfile, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    parse_podfile(&text, &podfile, shim_dir)
}

/// Subcommands supported by `xdev carthage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CarthageAction {
    /// Fetch and build dependencies (`carthage bootstrap`).
    Bootstrap,
    /// Resolve and update dependencies (`carthage update`).
    Update,
    /// Inspect `Cartfile` / `Cartfile.resolved` read-only.
    Plan,
}

impl CarthageAction {
    /// Canonical `carthage` subcommand string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bootstrap => "bootstrap",
            Self::Update => "update",
            Self::Plan => "plan",
        }
    }
}

/// Dependency origin keyword inside `Cartfile` / `Cartfile.resolved`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CarthageOriginKind {
    /// `github "owner/repo"` entry.
    Github,
    /// `git "url"` entry.
    Git,
    /// `binary "url"` entry.
    Binary,
}

/// Single parsed entry from `Cartfile` or `Cartfile.resolved`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CarthageDependency {
    /// Dependency source type.
    pub origin: CarthageOriginKind,
    /// Repository slug or URL.
    pub spec: String,
    /// Optional version constraint or pinned tag.
    pub version_constraint: Option<String>,
}

/// Pure-Rust `Carthage` build/resolution plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CarthagePlan {
    /// Path to `Cartfile` if present.
    pub cartfile_path: Option<PathBuf>,
    /// Path to `Cartfile.resolved` if present.
    pub resolved_path: Option<PathBuf>,
    /// Working directory containing `Cartfile`.
    pub working_dir: PathBuf,
    /// Selected `Carthage` action (`bootstrap`, `update`, `plan`).
    pub action: CarthageAction,
    /// Parsed `Cartfile` dependencies.
    pub dependencies: Vec<CarthageDependency>,
    /// Isolated shim directory under `.xdev/build/shims/`.
    pub shim_dir: PathBuf,
    /// Arguments passed to `carthage`.
    pub carthage_args: Vec<String>,
}

/// Parses `Cartfile` or `Cartfile.resolved` text into [`CarthageDependency`] entries.
///
/// # Errors
///
/// Returns [`XdevError`] if line bounds are exceeded or a non-empty entry is malformed.
pub fn parse_cartfile(text: &str) -> Result<Vec<CarthageDependency>, XdevError> {
    let mut deps = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        if idx >= MANIFEST_LINES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("Cartfile exceeds {MANIFEST_LINES_MAX} lines"),
            ));
        }
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((keyword, rest)) = line.split_once(char::is_whitespace) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("invalid Cartfile line: '{line}'"),
            ));
        };
        let origin = match keyword {
            "github" => CarthageOriginKind::Github,
            "git" => CarthageOriginKind::Git,
            "binary" => CarthageOriginKind::Binary,
            other => {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("unknown Cartfile origin '{other}'"),
                ));
            }
        };
        let quoted = extract_quoted_tokens(rest);
        let Some(spec) = quoted.first() else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("missing quoted dependency spec in Cartfile line: '{line}'"),
            ));
        };
        let after_spec = rest
            .split_once(spec.as_str())
            .map_or("", |(_, tail)| tail.trim_start_matches(['"', '\'']).trim());
        let version_constraint = (!after_spec.is_empty()).then(|| after_spec.to_owned());
        deps.push(CarthageDependency {
            origin,
            spec: spec.clone(),
            version_constraint,
        });
    }
    Ok(deps)
}

/// Plans `Carthage` execution for `project_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] when neither `Cartfile` nor `Cartfile.resolved` exists, or parsing fails.
pub fn plan_carthage(
    project_dir: &Path,
    action: CarthageAction,
    shim_dir: &Path,
) -> Result<CarthagePlan, XdevError> {
    let cartfile = project_dir.join("Cartfile");
    let resolved = project_dir.join("Cartfile.resolved");
    let cartfile_path = cartfile.is_file().then_some(cartfile);
    let resolved_path = resolved.is_file().then_some(resolved);
    let source = cartfile_path
        .as_deref()
        .or(resolved_path.as_deref())
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                format!(
                    "no Cartfile or Cartfile.resolved found in {}",
                    project_dir.display()
                ),
            )
        })?;
    let text = read_bounded_utf8(source, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let dependencies = parse_cartfile(&text)?;
    let carthage_args = match action {
        CarthageAction::Bootstrap | CarthageAction::Plan => vec![
            "bootstrap".to_owned(),
            "--use-xcframeworks".to_owned(),
            "--platform".to_owned(),
            "iOS".to_owned(),
            "--cache-builds".to_owned(),
        ],
        CarthageAction::Update => vec![
            "update".to_owned(),
            "--use-xcframeworks".to_owned(),
            "--platform".to_owned(),
            "iOS".to_owned(),
        ],
    };

    Ok(CarthagePlan {
        cartfile_path,
        resolved_path,
        working_dir: project_dir.to_path_buf(),
        action,
        dependencies,
        shim_dir: shim_dir.to_path_buf(),
        carthage_args,
    })
}

/// Single lane parsed from `fastlane/Fastfile`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FastlaneLane {
    /// Lane identifier (for example `beta`, `test`, `release`).
    pub name: String,
    /// Enclosing `platform :<name>` block if specified.
    pub platform: Option<String>,
    /// Preceding `desc "..."` description if present.
    pub description: Option<String>,
    /// Whether the lane body invokes `gym` / `build_app`.
    pub uses_gym: bool,
    /// Whether the lane body invokes `scan` / `run_tests`.
    pub uses_scan: bool,
    /// Whether the lane body invokes `match`.
    pub uses_match: bool,
}

/// Pure-Rust `Fastlane` execution plan backed by `xdev`'s `xcodebuild` stand-in `PATH`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FastlanePlan {
    /// Path to `fastlane/Fastfile` or `Fastfile`.
    pub fastfile_path: PathBuf,
    /// Project directory where `fastlane` runs.
    pub working_dir: PathBuf,
    /// Requested lane name.
    pub requested_lane: String,
    /// All lanes discovered in `Fastfile`.
    pub available_lanes: Vec<FastlaneLane>,
    /// Isolated shim directory providing `xcodebuild` and `xcrun` stand-ins.
    pub shim_dir: PathBuf,
    /// Arguments passed to `fastlane`.
    pub fastlane_args: Vec<String>,
    /// Whether `xcodebuild` stand-in shims are injected onto `PATH`.
    pub uses_xcodebuild_standin: bool,
}

/// Parses `fastlane/Fastfile` text into [`FastlaneLane`] entries.
///
/// # Errors
///
/// Returns [`XdevError`] when `Fastfile` exceeds line bounds or contains no recognized lanes.
pub fn parse_fastfile(text: &str) -> Result<Vec<FastlaneLane>, XdevError> {
    let mut lanes: Vec<FastlaneLane> = Vec::new();
    let mut current_platform: Option<String> = None;
    let mut pending_desc: Option<String> = None;

    for (idx, raw_line) in text.lines().enumerate() {
        if idx >= MANIFEST_LINES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("Fastfile exceeds {MANIFEST_LINES_MAX} lines"),
            ));
        }
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("default_platform(") || line.starts_with("platform ") {
            if let Some(plat) = extract_ruby_symbol(line) {
                current_platform = Some(plat);
            }
            continue;
        }
        if line.starts_with("desc ") {
            pending_desc = extract_quoted_tokens(line).into_iter().next();
            continue;
        }
        if line.starts_with("lane ")
            && let Some(name) = extract_ruby_symbol(line)
        {
            lanes.push(FastlaneLane {
                name,
                platform: current_platform.clone(),
                description: pending_desc.take(),
                uses_gym: false,
                uses_scan: false,
                uses_match: false,
            });
            continue;
        }
        if let Some(active) = lanes.last_mut() {
            if line.contains("gym") || line.contains("build_app") {
                active.uses_gym = true;
            }
            if line.contains("scan") || line.contains("run_tests") {
                active.uses_scan = true;
            }
            if line.starts_with("match") || line.contains("match(") {
                active.uses_match = true;
            }
        }
    }

    if lanes.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Fastfile does not declare any `lane :<name>` entries",
        ));
    }
    Ok(lanes)
}

fn extract_ruby_symbol(line: &str) -> Option<String> {
    let colon = line.find(':')?;
    let after = line.get(colon + 1..)?;
    let end = after
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(after.len());
    let sym = after.get(..end)?;
    (!sym.is_empty()).then(|| sym.to_owned())
}

/// Plans `Fastlane` lane execution for `project_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] when `Fastfile` is missing, malformed, or lacks `lane`.
pub fn plan_fastlane(
    project_dir: &Path,
    lane: &str,
    shim_dir: &Path,
) -> Result<FastlanePlan, XdevError> {
    let candidates = [
        (
            project_dir.join("fastlane/Fastfile"),
            project_dir.to_path_buf(),
        ),
        (project_dir.join("Fastfile"), project_dir.to_path_buf()),
        (
            project_dir.join("ios/fastlane/Fastfile"),
            project_dir.join("ios"),
        ),
    ];
    let (fastfile, working_dir) = candidates
        .into_iter()
        .find(|(path, _)| path.is_file())
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                format!(
                    "no fastlane/Fastfile, Fastfile, or ios/fastlane/Fastfile found in {}",
                    project_dir.display()
                ),
            )
        })?;
    let text = read_bounded_utf8(&fastfile, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
    let available_lanes = parse_fastfile(&text)?;
    let matched = available_lanes.iter().find(|item| item.name == lane);
    let Some(selected) = matched else {
        let names: Vec<&str> = available_lanes.iter().map(|l| l.name.as_str()).collect();
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "Fastfile lane '{lane}' not found (available: {})",
                names.join(", ")
            ),
        ));
    };
    let fastlane_args = match selected.platform.as_deref() {
        Some(plat) => vec![plat.to_owned(), lane.to_owned()],
        None => vec![lane.to_owned()],
    };

    Ok(FastlanePlan {
        fastfile_path: fastfile,
        working_dir,
        requested_lane: lane.to_owned(),
        available_lanes,
        shim_dir: shim_dir.to_path_buf(),
        fastlane_args,
        uses_xcodebuild_standin: true,
    })
}

/// Checks `project_dir` for unsupported `Bazel` `rules_apple` workspaces and returns an explicit
/// diagnostic error explaining the macOS `/usr/bin/xcrun` constraint truthfully.
///
/// # Errors
///
/// Returns [`XdevError`] with `ErrorCode::StageUnimplemented` when `WORKSPACE`, `WORKSPACE.bazel`,
/// `MODULE.bazel`, `BUILD.bazel`, or `BUILD` loads `rules_apple` (directly, in-tree via
/// `//apple:ios.bzl`, or in an ancestor Bazel workspace manifest above a package `BUILD` file).
pub fn check_bazel_rules_apple_unsupported(project_dir: &Path) -> Result<(), XdevError> {
    const BAZEL_FILES: [&str; 5] = [
        "WORKSPACE",
        "WORKSPACE.bazel",
        "MODULE.bazel",
        "BUILD.bazel",
        "BUILD",
    ];
    for name in BAZEL_FILES {
        let path = project_dir.join(name);
        if !path.is_file() {
            continue;
        }
        let text = read_bounded_utf8(&path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
        if bazel_manifest_uses_rules_apple(name, &text) {
            return Err(bazel_rules_apple_refusal_error(&path));
        }
    }
    let has_package_build =
        project_dir.join("BUILD").is_file() || project_dir.join("BUILD.bazel").is_file();
    if has_package_build {
        check_bazel_ancestor_workspaces(project_dir)?;
    }
    Ok(())
}

fn bazel_manifest_uses_rules_apple(file_name: &str, text: &str) -> bool {
    if text.contains("rules_apple") || text.contains("build_bazel_rules_apple") {
        return true;
    }
    if matches!(file_name, "BUILD" | "BUILD.bazel") {
        let loads_apple_bzl = [
            "//apple:ios.bzl",
            "//apple:macos.bzl",
            "//apple:tvos.bzl",
            "//apple:watchos.bzl",
            "//apple:visionos.bzl",
        ]
        .iter()
        .any(|pat| text.contains(pat));
        let uses_apple_rule = text.contains("ios_application(") || text.contains("ios_unit_test(");
        return loads_apple_bzl && uses_apple_rule;
    }
    false
}

fn check_bazel_ancestor_workspaces(project_dir: &Path) -> Result<(), XdevError> {
    const WORKSPACE_FILES: [&str; 3] = ["WORKSPACE", "WORKSPACE.bazel", "MODULE.bazel"];
    for ancestor in project_dir.ancestors().skip(1).take(6) {
        for name in WORKSPACE_FILES {
            let path = ancestor.join(name);
            if !path.is_file() {
                continue;
            }
            let text = read_bounded_utf8(&path, ECOSYSTEM_MANIFEST_BYTES_MAX)?;
            if text.contains("rules_apple") || text.contains("build_bazel_rules_apple") {
                return Err(bazel_rules_apple_refusal_error(&path));
            }
        }
        if ancestor.join(".git").exists() {
            break;
        }
    }
    Ok(())
}

/// Constructs the structured refusal [`XdevError`] for unsupported `Bazel` `rules_apple` projects.
#[must_use]
pub fn bazel_rules_apple_refusal_error(manifest_path: &Path) -> XdevError {
    XdevError::new(
        ErrorCode::StageUnimplemented,
        format!(
            "Bazel `rules_apple` workspace ({}) is unsupported on Linux: apple_support and rules_apple actions invoke macOS-only `/usr/bin/xcrun`, `/usr/bin/codesign`, and `@local_config_xcode` by absolute path",
            manifest_path.display()
        ),
    )
    .with_hint(
        "build Bazel `rules_apple` targets on macOS, or patch `apple_support` / `rules_swift` / `rules_apple` to resolve `xcrun` from `PATH` with a custom `@local_config_xcode`",
    )
}

// ---------------------------------------------------------------------------
// Shared pure parsing helpers
// ---------------------------------------------------------------------------

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '#' && !in_single && !in_double {
            return line.get(..idx).unwrap_or(line);
        }
    }
    line
}

fn strip_toml_comment(line: &str) -> &str {
    strip_yaml_comment(line)
}

fn unquote_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed
            .get(1..trimmed.len() - 1)
            .unwrap_or(trimmed)
            .to_owned();
    }
    trimmed.to_owned()
}

fn extract_quoted_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut quote: Option<char> = None;
    let mut start = 0usize;
    for (idx, ch) in line.char_indices() {
        match quote {
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                start = idx + ch.len_utf8();
            }
            Some(q) if ch == q => {
                if let Some(tok) = line.get(start..idx) {
                    tokens.push(tok.to_owned());
                }
                quote = None;
            }
            _ => {}
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn parses_xcworkspace_and_rejects_traversal_and_absolute_escapes() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("Demo.xcworkspace");
        fs::create_dir_all(&ws).unwrap();
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Workspace version="1.0">
  <FileRef location="group:Demo.xcodeproj"/>
  <Group location="group:Packages">
    <FileRef location="group:Core/Core.xcodeproj"/>
  </Group>
  <FileRef location="container:Pods/Pods.xcodeproj"/>
</Workspace>"#;
        fs::write(ws.join("contents.xcworkspacedata"), xml).unwrap();

        let parsed = read_xcworkspace(&ws).unwrap();
        assert_eq!(parsed.file_refs.len(), 3);
        assert_eq!(parsed.project_paths.len(), 3);
        assert!(
            parsed
                .project_paths
                .contains(&dir.path().join("Demo.xcodeproj"))
        );
        assert!(
            parsed
                .project_paths
                .contains(&dir.path().join("Packages/Core/Core.xcodeproj"))
        );
        assert!(
            parsed
                .project_paths
                .contains(&dir.path().join("Pods/Pods.xcodeproj"))
        );

        for bad_loc in [
            "group:../Escape.xcodeproj",
            "container:sub/../../Escape.xcodeproj",
            "group:/etc/passwd",
            "absolute:/tmp/Escape.xcodeproj",
            "developer:SDKs/Foo.xcodeproj",
        ] {
            let bad_xml =
                format!(r#"<Workspace version="1.0"><FileRef location="{bad_loc}"/></Workspace>"#);
            let err = parse_xcworkspace_xml(&bad_xml, dir.path()).unwrap_err();
            assert_eq!(
                err.code(),
                ErrorCode::InvalidArgument,
                "failed for {bad_loc}"
            );
        }
    }

    #[test]
    fn parses_xcodebuild_cli_and_rejects_invalid_combinations() {
        let args: Vec<String> = [
            "-workspace",
            "App.xcworkspace",
            "-scheme",
            "App",
            "-configuration",
            "Release",
            "-sdk",
            "iphoneos",
            "-destination",
            "generic/platform=iOS",
            "-derivedDataPath",
            ".xdev/dd",
            "-archivePath",
            "build/App.xcarchive",
            "clean",
            "archive",
            "CODE_SIGNING_ALLOWED=NO",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let parsed = parse_xcodebuild_args(&args).unwrap();
        assert_eq!(parsed.workspace, Some(PathBuf::from("App.xcworkspace")));
        assert_eq!(parsed.scheme.as_deref(), Some("App"));
        assert_eq!(parsed.configuration.as_deref(), Some("Release"));
        assert_eq!(
            parsed.actions,
            vec![XcodebuildAction::Clean, XcodebuildAction::Archive]
        );
        assert_eq!(
            parsed
                .build_settings
                .get("CODE_SIGNING_ALLOWED")
                .map(String::as_str),
            Some("NO")
        );

        let conflict: Vec<String> = ["-project", "A.xcodeproj", "-workspace", "A.xcworkspace"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            parse_xcodebuild_args(&conflict).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );

        let missing_export: Vec<String> =
            ["-exportArchive"].iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            parse_xcodebuild_args(&missing_export).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn plans_flutter_and_kmp_compose_builds() {
        let dir = TempDir::new().unwrap();

        let fl_dir = dir.path().join("flutter_app");
        fs::create_dir_all(&fl_dir).unwrap();
        fs::write(
            fl_dir.join("pubspec.yaml"),
            "name: hello_flutter\nversion: 1.2.3+45\ndependencies:\n  flutter:\n    sdk: flutter\n  path_provider: ^2.0.0\n",
        )
        .unwrap();
        let fl_plan = plan_flutter_build(&fl_dir, BuildConfiguration::Debug).unwrap();
        assert_eq!(fl_plan.app_name, "hello_flutter");
        assert_eq!(fl_plan.effective_configuration, BuildConfiguration::Release);
        assert_eq!(fl_plan.target_triple, "arm64-apple-ios");
        assert_eq!(fl_plan.build_name.as_deref(), Some("1.2.3"));
        assert_eq!(fl_plan.build_number.as_deref(), Some("45"));
        assert!(fl_plan.release_only_note.is_some());
        assert!(validate_flutter_device_release_target("x86_64", "ios", "release").is_err());

        let kmp_dir = dir.path().join("kmp_app");
        fs::create_dir_all(kmp_dir.join("composeApp")).unwrap();
        fs::write(
            kmp_dir.join("composeApp/build.gradle.kts"),
            "plugins {\n  kotlin(\"multiplatform\")\n  id(\"org.jetbrains.compose\")\n}\nkotlin {\n  iosArm64()\n  iosSimulatorArm64()\n  targets.withType<org.jetbrains.kotlin.gradle.plugin.mpp.KotlinNativeTarget> {\n    binaries.framework { baseName = \"ComposeApp\"; isStatic = true }\n  }\n}\n",
        )
        .unwrap();
        let kmp_plan = plan_kmp_build(&kmp_dir, BuildConfiguration::Release).unwrap();
        assert_eq!(kmp_plan.module_path, ":composeApp");
        assert_eq!(kmp_plan.framework_name, "ComposeApp");
        assert!(kmp_plan.is_compose_multiplatform);
        assert_eq!(kmp_plan.link_kind, KmpFrameworkLinkKind::Dynamic);
    }

    #[test]
    fn plans_rust_and_dotnet_with_publish_aot_gate() {
        let dir = TempDir::new().unwrap();

        let tauri_dir = dir.path().join("tauri_app");
        fs::create_dir_all(tauri_dir.join("src-tauri")).unwrap();
        fs::write(
            tauri_dir.join("src-tauri/Cargo.toml"),
            "[package]\nname = \"tauri_mobile\"\nversion = \"0.2.0\"\n[lib]\ncrate-type = [\"staticlib\", \"rlib\"]\n[dependencies]\ntauri = \"2.0\"\n",
        )
        .unwrap();
        fs::write(
            tauri_dir.join("src-tauri/tauri.conf.json"),
            r#"{"productName":"TauriMobile","identifier":"dev.stackflip.tauri","version":"0.2.0"}"#,
        )
        .unwrap();
        let rust_plan = plan_rust_ios_build(
            &tauri_dir,
            BuildConfiguration::Release,
            false,
            &dir.path().join("shims"),
            None,
        )
        .unwrap();
        assert_eq!(rust_plan.framework, RustIosFramework::Tauri);
        assert_eq!(rust_plan.bundle_identifier, "dev.stackflip.tauri");
        assert_eq!(
            rust_plan.scene_delegate_class.as_deref(),
            Some("TaoSceneDelegate")
        );
        assert!(
            rust_plan
                .darwin_env
                .contains_key("CARGO_TARGET_AARCH64_APPLE_IOS_LINKER")
        );

        let dotnet_dir = dir.path().join("dotnet_app");
        fs::create_dir_all(&dotnet_dir).unwrap();
        fs::write(
            dotnet_dir.join("Hello.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net10.0-ios</TargetFramework></PropertyGroup></Project>\n",
        )
        .unwrap();
        let err = plan_dotnet_ios_build(
            &dotnet_dir,
            BuildConfiguration::Release,
            false,
            &dir.path().join("Xcode.app"),
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);
        assert!(err.message().contains("PublishAot"));

        fs::write(
            dotnet_dir.join("Hello.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net10.0-ios</TargetFramework><PublishAot>true</PublishAot><ApplicationId>dev.stackflip.hello</ApplicationId></PropertyGroup></Project>\n",
        )
        .unwrap();
        let dn_plan = plan_dotnet_ios_build(
            &dotnet_dir,
            BuildConfiguration::Release,
            false,
            &dir.path().join("Xcode.app"),
        )
        .unwrap();
        assert_eq!(dn_plan.target_framework, "net10.0-ios");
        assert!(dn_plan.publish_aot);
    }

    #[test]
    fn plans_cocoapods_carthage_fastlane_and_bazel_refusal() {
        let dir = TempDir::new().unwrap();
        let shim_dir = dir.path().join("shims");

        fs::write(
            dir.path().join("Podfile"),
            "platform :ios, '16.0'\nuse_frameworks!\ntarget 'Demo' do\n  pod 'Alamofire'\nend\n",
        )
        .unwrap();
        let pods = plan_cocoapods(dir.path(), &shim_dir).unwrap();
        assert_eq!(pods.platform_version.as_deref(), Some("16.0"));
        assert_eq!(pods.pods, vec!["Alamofire".to_owned()]);
        assert!(pods.uses_frameworks);

        fs::write(
            dir.path().join("Cartfile"),
            "github \"Alamofire/Alamofire\" ~> 5.8\nbinary \"https://example.com/Foo.json\" == 1.0\n",
        )
        .unwrap();
        let carthage = plan_carthage(dir.path(), CarthageAction::Bootstrap, &shim_dir).unwrap();
        assert_eq!(carthage.dependencies.len(), 2);

        fs::create_dir_all(dir.path().join("fastlane")).unwrap();
        fs::write(
            dir.path().join("fastlane/Fastfile"),
            "default_platform(:ios)\nplatform :ios do\n  desc \"Build beta\"\n  lane :beta do\n    gym(scheme: \"Demo\")\n  end\nend\n",
        )
        .unwrap();
        let fastlane = plan_fastlane(dir.path(), "beta", &shim_dir).unwrap();
        assert_eq!(fastlane.fastlane_args, vec!["ios", "beta"]);
        assert!(fastlane.available_lanes[0].uses_gym);
        assert!(plan_fastlane(dir.path(), "missing_lane", &shim_dir).is_err());

        fs::write(
            dir.path().join("WORKSPACE"),
            "load(\"@build_bazel_rules_apple//apple:repositories.bzl\", \"apple_rules_dependencies\")\n",
        )
        .unwrap();
        let bazel_err = check_bazel_rules_apple_unsupported(dir.path()).unwrap_err();
        assert_eq!(bazel_err.code(), ErrorCode::StageUnimplemented);
        assert!(bazel_err.message().contains("/usr/bin/xcrun"));

        let rn_dir = TempDir::new().unwrap();
        fs::create_dir_all(rn_dir.path().join("ios/fastlane")).unwrap();
        fs::write(
            rn_dir.path().join("ios/Podfile"),
            "platform :ios, podfile_properties['ios.deploymentTarget'] || '16.4'\ntarget 'App' do\nend\n",
        )
        .unwrap();
        fs::write(
            rn_dir.path().join("ios/fastlane/Fastfile"),
            "platform :ios do\n  lane :release do\n    gym\n  end\nend\n",
        )
        .unwrap();
        let rn_pods = plan_cocoapods(rn_dir.path(), &shim_dir).unwrap();
        assert_eq!(rn_pods.platform_version.as_deref(), Some("16.4"));
        let rn_tools = inspect_ecosystem_tools(rn_dir.path()).unwrap();
        assert!(rn_tools.has_fastlane);
        let rn_fl = plan_fastlane(rn_dir.path(), "release", &shim_dir).unwrap();
        assert_eq!(rn_fl.working_dir, rn_dir.path().join("ios"));
    }

    #[test]
    fn discovers_nested_workspace_xcodeproj_and_skips_pods_xcodeproj() {
        let dir = TempDir::new().unwrap();
        let ios = dir.path().join("ios");
        fs::create_dir_all(ios.join("app/app.xcodeproj")).unwrap();
        fs::create_dir_all(ios.join("sdk/sdk.xcodeproj")).unwrap();
        fs::create_dir_all(ios.join("Pods/Pods.xcodeproj")).unwrap();
        fs::create_dir_all(ios.join("Demo.xcworkspace")).unwrap();
        fs::write(ios.join("app/app.xcodeproj/project.pbxproj"), "// app\n").unwrap();
        fs::write(ios.join("sdk/sdk.xcodeproj/project.pbxproj"), "// sdk\n").unwrap();
        fs::write(ios.join("Pods/Pods.xcodeproj/project.pbxproj"), "// pods\n").unwrap();
        fs::write(
            ios.join("Demo.xcworkspace/contents.xcworkspacedata"),
            "<Workspace version=\"1.0\"><FileRef location=\"group:app/app.xcodeproj\"/><FileRef location=\"group:sdk/sdk.xcodeproj\"/><FileRef location=\"group:Pods/Pods.xcodeproj\"/></Workspace>",
        )
        .unwrap();

        let tools = inspect_ecosystem_tools(dir.path()).unwrap();
        assert_eq!(
            tools.xcodeproj_paths,
            vec![
                PathBuf::from("ios/app/app.xcodeproj"),
                PathBuf::from("ios/sdk/sdk.xcodeproj"),
            ]
        );
        assert_eq!(
            tools.xcworkspace_paths,
            vec![PathBuf::from("ios/Demo.xcworkspace")]
        );
    }

    #[test]
    fn parses_multiline_xcworkspace_attrs_and_pre_generation_tuist_xcodegen() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("SignalLike.xcworkspace");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("contents.xcworkspacedata"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Workspace\n   version = \"1.0\">\n   <FileRef\n      location = \"group:Signal.xcodeproj\">\n   </FileRef>\n   <FileRef\n      location = \"group:BinaryDependencies\">\n   </FileRef>\n</Workspace>\n",
        )
        .unwrap();
        let manifest = read_xcworkspace(&ws).unwrap();
        assert_eq!(
            manifest.project_paths,
            vec![dir.path().join("Signal.xcodeproj")]
        );
        assert_eq!(manifest.file_refs.len(), 2);

        let tuist = dir.path().join("MensaDemo");
        fs::create_dir_all(&tuist).unwrap();
        fs::write(tuist.join("Project.swift"), "import ProjectDescription\n").unwrap();
        let plan = plan_swift_build(
            &tuist,
            &XcodebuildCommand::default(),
            &tuist.join(".xdev/build"),
            None,
        )
        .unwrap();
        assert_eq!(plan.container_kind, XcodeContainerKind::TuistManifest);
        assert_eq!(plan.swbuild_args, Vec::<String>::new());
        let list = inspect_xcode_list(&tuist, &XcodebuildCommand::default()).unwrap();
        assert_eq!(list.name, "MensaDemo");

        let xg = dir.path().join("BitwardenLike");
        fs::create_dir_all(&xg).unwrap();
        fs::write(xg.join("project-ios.yml"), "name: BitwardenLike\n").unwrap();
        let xg_plan = plan_swift_build(
            &xg,
            &XcodebuildCommand::default(),
            &xg.join(".xdev/build"),
            None,
        )
        .unwrap();
        assert_eq!(xg_plan.container_kind, XcodeContainerKind::XcodeGenSpec);
    }

    #[test]
    fn detects_and_plans_kmp_alias_dot_and_convention_plugin_multiline_settings() {
        let dir = TempDir::new().unwrap();

        // Shape 1: KaMPKit-style `alias(libs.plugins.kotlin.multiplatform)` + `ios/*.xcodeproj`.
        let kamp = dir.path().join("kamp");
        fs::create_dir_all(kamp.join("shared")).unwrap();
        fs::create_dir_all(kamp.join("ios/KaMP.xcodeproj")).unwrap();
        fs::write(
            kamp.join("ios/KaMP.xcodeproj/project.pbxproj"),
            "// !$*UTF8*$!\n{ objects = {}; }\n",
        )
        .unwrap();
        fs::write(
            kamp.join("build.gradle.kts"),
            "plugins {\n  alias(libs.plugins.kotlin.multiplatform) apply false\n}\n",
        )
        .unwrap();
        fs::write(
            kamp.join("shared/build.gradle.kts"),
            "plugins {\n  alias(libs.plugins.kotlin.multiplatform)\n}\nkotlin {\n  listOf(iosX64(), iosArm64(), iosSimulatorArm64()).forEach {\n    it.binaries.framework { isStatic = false }\n  }\n}\n",
        )
        .unwrap();
        let kamp_tools = inspect_ecosystem_tools(&kamp).unwrap();
        assert_eq!(
            kamp_tools.kmp_gradle.as_deref(),
            Some(Path::new("shared/build.gradle.kts"))
        );
        let kamp_plan = plan_kmp_build(&kamp, BuildConfiguration::Debug).unwrap();
        assert_eq!(kamp_plan.module_path, ":shared");
        assert_eq!(kamp_plan.link_kind, KmpFrameworkLinkKind::Dynamic);
        assert_eq!(kamp_plan.ios_app_dir, Some(kamp.join("ios")));

        // Shape 2: Tivi-style convention plugin + multiline `include(...)` + `includeGroupByRegex`.
        let conv = dir.path().join("tivi");
        let conv_pkg = conv.join("gradle/build-logic/convention/src/main/kotlin/app/demo/gradle");
        fs::create_dir_all(&conv_pkg).unwrap();
        fs::create_dir_all(conv.join("core/base")).unwrap();
        fs::create_dir_all(conv.join("shared/prod")).unwrap();
        fs::create_dir_all(conv.join("ios-app")).unwrap();
        fs::write(
            conv.join("settings.gradle.kts"),
            "pluginManagement { includeBuild(\"gradle/build-logic\"); repositories { google { content { includeGroupByRegex(\"com\\\\.android.*\") } } } }\ninclude(\n  \":core:base\",\n  \":shared:prod\",\n)\n",
        )
        .unwrap();
        fs::write(
            conv.join("gradle/build-logic/convention/build.gradle.kts"),
            "gradlePlugin {\n  plugins {\n    register(\"kmp\") {\n      id = \"app.demo.kotlin.multiplatform\"\n      implementationClass = \"app.demo.gradle.KmpConvPlugin\"\n    }\n    register(\"cmp\") {\n      id = \"app.demo.compose\"\n      implementationClass = \"app.demo.gradle.ComposeConvPlugin\"\n    }\n  }\n}\n",
        )
        .unwrap();
        fs::write(
            conv_pkg.join("KmpConvPlugin.kt"),
            "class KmpConvPlugin {\n  fun apply() { apply(\"org.jetbrains.kotlin.multiplatform\"); iosArm64(); iosSimulatorArm64() }\n}\n",
        )
        .unwrap();
        fs::write(
            conv_pkg.join("ComposeConvPlugin.kt"),
            "class ComposeConvPlugin {\n  fun apply() { apply(\"org.jetbrains.compose\") }\n}\n",
        )
        .unwrap();
        fs::write(
            conv.join("core/base/build.gradle.kts"),
            "plugins { id(\"app.demo.kotlin.multiplatform\") }\n",
        )
        .unwrap();
        fs::write(
            conv.join("shared/prod/build.gradle.kts"),
            "plugins {\n  id(\"app.demo.kotlin.multiplatform\")\n  id(\"app.demo.compose\")\n}\nkotlin {\n  targets.withType<KotlinNativeTarget>().configureEach {\n    binaries.framework { isStatic = true; baseName = \"DemoKt\" }\n  }\n}\n",
        )
        .unwrap();
        let conv_plan = plan_kmp_build(&conv, BuildConfiguration::Debug).unwrap();
        assert_eq!(conv_plan.module_path, ":shared:prod");
        assert_eq!(conv_plan.framework_name, "DemoKt");
        assert!(conv_plan.is_compose_multiplatform);
        assert_eq!(conv_plan.link_kind, KmpFrameworkLinkKind::Dynamic);
        assert_eq!(conv_plan.ios_app_dir, Some(conv.join("ios-app")));
    }

    #[test]
    fn detects_and_plans_cargo_workspace_with_cfg_ios_examples() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("objc2_ws");
        fs::create_dir_all(ws.join("crates/core-lib/src")).unwrap();
        fs::create_dir_all(ws.join("examples/app")).unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\n  \"crates/*\",\n  \"examples/*\",\n]\nresolver = \"2\"\n",
        )
        .unwrap();
        fs::write(
            ws.join("crates/core-lib/Cargo.toml"),
            "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\n[target.'cfg(target_os = \"ios\")'.dependencies]\nlibc = \"0.2\"\n",
        )
        .unwrap();
        fs::write(ws.join("crates/core-lib/src/lib.rs"), "").unwrap();
        fs::write(
            ws.join("examples/app/Cargo.toml"),
            "[package]\nname = \"examples-app\"\nversion = \"0.0.0\"\n[[example]]\nname = \"hello\"\npath = \"hello.rs\"\n[target.'cfg(any(target_os = \"ios\", target_os = \"tvos\"))'.dependencies]\nobjc2-ui-kit = \"0.3\"\n",
        )
        .unwrap();
        fs::write(ws.join("examples/app/hello.rs"), "fn main() {}\n").unwrap();

        let tools = inspect_ecosystem_tools(&ws).unwrap();
        assert_eq!(tools.rust_framework, Some(RustIosFramework::GenericCargo));

        let plan = plan_rust_ios_build(
            &ws,
            BuildConfiguration::Debug,
            false,
            &ws.join("shims"),
            None,
        )
        .unwrap();
        assert_eq!(plan.crate_dir, ws.join("examples/app"));
        assert_eq!(plan.package_name, "examples-app");
        assert_eq!(
            plan.cargo_args,
            vec!["build", "--examples", "--target", "aarch64-apple-ios"]
        );
    }

    #[test]
    fn detects_and_inspects_dotnet_subdirs_and_conditional_tfms() {
        let dir = TempDir::new().unwrap();
        let multi = dir.path().join("maui_samples");
        fs::create_dir_all(multi.join("AppIntents/Sample")).unwrap();
        fs::create_dir_all(multi.join("AppIntents/Sample.Binding")).unwrap();
        fs::write(
            multi.join("AppIntents/Sample.Binding/Sample.Binding.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net10.0-ios</TargetFramework><IsBindingProject>true</IsBindingProject></PropertyGroup></Project>\n",
        )
        .unwrap();
        fs::write(
            multi.join("AppIntents/Sample/Sample.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <OutputType>Exe</OutputType>\n    <UseMaui>true</UseMaui>\n    <TargetFrameworks>net10.0-android</TargetFrameworks>\n    <TargetFrameworks Condition=\"!$([MSBuild]::IsOSPlatform('linux'))\">$(TargetFrameworks);net10.0-ios;net10.0-maccatalyst</TargetFrameworks>\n    <SupportedOSPlatformVersion Condition=\"$([MSBuild]::GetTargetPlatformIdentifier('$(TargetFramework)')) == 'ios'\">15.0</SupportedOSPlatformVersion>\n    <SupportedOSPlatformVersion Condition=\"$([MSBuild]::GetTargetPlatformIdentifier('$(TargetFramework)')) == 'android'\">21.0</SupportedOSPlatformVersion>\n  </PropertyGroup>\n</Project>\n",
        )
        .unwrap();
        let tools = inspect_ecosystem_tools(&multi).unwrap();
        assert_eq!(
            tools.dotnet_csproj.as_deref(),
            Some(Path::new("AppIntents/Sample/Sample.csproj"))
        );
        let plan = inspect_dotnet_ios_plan(
            &multi,
            BuildConfiguration::Debug,
            false,
            &multi.join("Xcode"),
        )
        .unwrap();
        assert_eq!(plan.target_framework, "net10.0-ios");
        assert_eq!(plan.min_os_version.as_deref(), Some("15.0"));
        assert!(!plan.publish_aot);
        assert!(plan.is_maui);
        assert_eq!(
            plan_dotnet_ios_build(
                &multi,
                BuildConfiguration::Debug,
                false,
                &multi.join("Xcode")
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn detects_and_inspects_dotnet_msbuild_props_and_sparse_ios_fallback() {
        let dir = TempDir::new().unwrap();
        let avalonia = dir.path().join("avalonia");
        fs::create_dir_all(avalonia.join("build")).unwrap();
        fs::create_dir_all(avalonia.join("samples/Control.iOS")).unwrap();
        fs::write(
            avalonia.join("Directory.Build.props"),
            "<Project><Import Project=\"$(MSBuildThisFileDirectory)/build/TargetFrameworks.props\"/></Project>\n",
        )
        .unwrap();
        fs::write(
            avalonia.join("build/TargetFrameworks.props"),
            "<Project><PropertyGroup><AvsIOSTfm>net10.0-ios</AvsIOSTfm><AvsMinIOS>14.0</AvsMinIOS></PropertyGroup></Project>\n",
        )
        .unwrap();
        fs::write(
            avalonia.join("samples/Control.iOS/Control.iOS.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>$(AvsIOSTfm)</TargetFramework><SupportedOSPlatformVersion>$(AvsMinIOS)</SupportedOSPlatformVersion></PropertyGroup></Project>\n",
        )
        .unwrap();
        let av_plan = inspect_dotnet_ios_plan(
            &avalonia.join("samples/Control.iOS"),
            BuildConfiguration::Release,
            false,
            &avalonia.join("Xcode"),
        )
        .unwrap();
        assert_eq!(av_plan.target_framework, "net10.0-ios");
        assert_eq!(av_plan.min_os_version.as_deref(), Some("14.0"));

        let sparse = dir.path().join("sparse_ios");
        fs::create_dir_all(&sparse).unwrap();
        fs::write(
            sparse.join("Demo.iOS.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>$(AvsCurrentIOSTargetFramework)</TargetFramework></PropertyGroup></Project>\n",
        )
        .unwrap();
        fs::write(
            sparse.join("Info.plist"),
            "<plist><dict><key>LSRequiresIPhoneOS</key><true/></dict></plist>\n",
        )
        .unwrap();
        let sp_plan = inspect_dotnet_ios_plan(
            &sparse,
            BuildConfiguration::Debug,
            false,
            &sparse.join("Xcode"),
        )
        .unwrap();
        assert_eq!(sp_plan.target_framework, "net10.0-ios");
    }

    #[test]
    fn rejects_in_tree_and_nested_bazel_rules_apple() {
        let dir = TempDir::new().unwrap();
        let pkg = dir.path().join("examples/ios/HelloWorldSwift");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            "load(\"//apple:ios.bzl\", \"ios_application\")\nios_application(name = \"HelloWorldSwift\")\n",
        )
        .unwrap();
        let err = check_bazel_rules_apple_unsupported(&pkg).unwrap_err();
        assert_eq!(err.code(), ErrorCode::StageUnimplemented);

        let nested = dir.path().join("workspace_root/submodules/App");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            dir.path().join("workspace_root/MODULE.bazel"),
            "module(name = \"rules_apple\", version = \"0\")\n",
        )
        .unwrap();
        fs::write(nested.join("BUILD.bazel"), "cc_library(name = \"lib\")\n").unwrap();
        let nested_err = check_bazel_rules_apple_unsupported(&nested).unwrap_err();
        assert_eq!(nested_err.code(), ErrorCode::StageUnimplemented);
    }

    #[test]
    fn detects_and_plans_external_kmp_convention_plugin() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("gradle")).unwrap();
        fs::create_dir_all(dir.path().join("core/base")).unwrap();
        fs::create_dir_all(dir.path().join("ios-framework")).unwrap();
        fs::create_dir_all(dir.path().join("ios/App.xcodeproj")).unwrap();
        fs::write(
            dir.path().join("gradle/libs.versions.toml"),
            "[plugins]\nmultiplatform = { id = \"org.jetbrains.kotlin.multiplatform\", version = \"2.1\" }\napp-kmp = { id = \"io.example.gradle.plugins.multiplatform\", version = \"1.0\" }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("settings.gradle.kts"),
            "include(\n  \":core:base\",\n  \":ios-framework\",\n)\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("build.gradle.kts"),
            "plugins {\n  alias(libs.plugins.multiplatform) apply false\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("core/base/build.gradle.kts"),
            "plugins { alias(libs.plugins.app.kmp) }\nscaffold { addAndroidTarget() }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("ios-framework/build.gradle.kts"),
            "plugins { alias(libs.plugins.app.kmp) }\nscaffold { addIosTargetsWithXcFramework(frameworkName = \"TvManiac\") }\n",
        )
        .unwrap();

        let tools = inspect_ecosystem_tools(dir.path()).unwrap();
        assert_eq!(
            tools.kmp_gradle.as_deref(),
            Some(Path::new("ios-framework/build.gradle.kts"))
        );
        let plan = plan_kmp_build(dir.path(), BuildConfiguration::Debug).unwrap();
        assert_eq!(plan.framework_name, "TvManiac");
        assert_eq!(plan.module_path, ":ios-framework");
        assert_eq!(
            plan.gradle_tasks,
            vec![
                ":ios-framework:compileKotlinIosArm64",
                ":ios-framework:linkDebugFrameworkIosArm64"
            ]
        );
    }

    #[test]
    fn discovers_capacitor_nested_podfile() {
        let dir = TempDir::new().unwrap();
        let cap_ios = dir.path().join("ios/App");
        fs::create_dir_all(cap_ios.join("App.xcodeproj")).unwrap();
        fs::write(cap_ios.join("App.xcodeproj/project.pbxproj"), "// pbx\n").unwrap();
        fs::write(
            cap_ios.join("Podfile"),
            "platform :ios, '14.0'\ntarget 'App' do\n  pod 'Alamofire', '~> 5.5'\nend\n",
        )
        .unwrap();

        let tools = inspect_ecosystem_tools(dir.path()).unwrap();
        assert!(tools.has_cocoapods);
        let plan = plan_cocoapods(dir.path(), &dir.path().join("shims/cocoapods")).unwrap();
        assert_eq!(plan.working_dir, cap_ios);
        assert_eq!(plan.platform_version.as_deref(), Some("14.0"));
    }

    #[test]
    fn plans_flutter_and_swiftbuild_for_simulator_targets() {
        let dir = TempDir::new().unwrap();
        let fl_dir = dir.path().join("fl_sim");
        fs::create_dir_all(&fl_dir).unwrap();
        fs::write(
            fl_dir.join("pubspec.yaml"),
            "name: hello_flutter\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        let fl_dbg = plan_flutter_build_for_target(
            &fl_dir,
            BuildConfiguration::Debug,
            EcosystemIosTarget::SimulatorX86_64,
        )
        .unwrap();
        assert_eq!(fl_dbg.effective_configuration, BuildConfiguration::Debug);
        assert_eq!(fl_dbg.target_arch, "x86_64");
        assert_eq!(fl_dbg.target_platform, "ios-simulator");
        assert_eq!(fl_dbg.target_triple, "x86_64-apple-ios-simulator");
        assert_eq!(fl_dbg.release_only_note, None);
        assert!(
            fl_dbg
                .flutter_assemble_args
                .contains(&"-dSdkRoot=iphonesimulator".to_owned())
        );
        assert!(
            fl_dbg
                .flutter_assemble_args
                .contains(&"debug_ios_bundle_flutter_assets".to_owned())
        );

        let fl_rel = plan_flutter_build_for_target(
            &fl_dir,
            BuildConfiguration::Release,
            EcosystemIosTarget::SimulatorArm64,
        )
        .unwrap();
        assert_eq!(fl_rel.effective_configuration, BuildConfiguration::Release);
        assert_eq!(fl_rel.target_arch, "arm64");
        assert_eq!(fl_rel.target_triple, "arm64-apple-ios-simulator");
        assert!(
            fl_rel
                .flutter_assemble_args
                .contains(&"release_ios_bundle_flutter_assets".to_owned())
        );

        let xc_dir = dir.path().join("xc_sim");
        fs::create_dir_all(xc_dir.join("SimApp.xcodeproj")).unwrap();
        let mut settings = BTreeMap::new();
        settings.insert("ARCHS".to_owned(), "x86_64".to_owned());
        settings.insert("ONLY_ACTIVE_ARCH".to_owned(), "YES".to_owned());
        let xb_cmd = XcodebuildCommand {
            project: Some(PathBuf::from("SimApp.xcodeproj")),
            sdk: Some("iphonesimulator".to_owned()),
            destinations: vec!["generic/platform=iOS Simulator".to_owned()],
            build_settings: settings,
            ..XcodebuildCommand::default()
        };
        let sw_plan = plan_swift_build(&xc_dir, &xb_cmd, &dir.path().join("build"), None).unwrap();
        assert_eq!(sw_plan.sdk, "iphonesimulator");
        assert!(sw_plan.swbuild_args.contains(&"ARCHS=x86_64".to_owned()));
        assert!(
            sw_plan
                .swbuild_args
                .contains(&"ONLY_ACTIVE_ARCH=YES".to_owned())
        );
    }

    #[test]
    fn plans_kmp_for_simulator_targets_and_rejects_missing_arch() {
        let dir = TempDir::new().unwrap();
        let kmp_dir = dir.path().join("kmp_sim");
        fs::create_dir_all(kmp_dir.join("composeApp")).unwrap();
        fs::write(
            kmp_dir.join("composeApp/build.gradle.kts"),
            "plugins { kotlin(\"multiplatform\") }\nkotlin { iosArm64(); iosX64() }\n",
        )
        .unwrap();
        let kmp_x64 = plan_kmp_build_for_target(
            &kmp_dir,
            BuildConfiguration::Debug,
            EcosystemIosTarget::SimulatorX86_64,
        )
        .unwrap();
        assert_eq!(kmp_x64.target_triple, "x86_64-apple-ios-simulator");
        assert_eq!(
            kmp_x64.gradle_tasks,
            vec![
                ":composeApp:compileKotlinIosX64",
                ":composeApp:linkDebugFrameworkIosX64"
            ]
        );
        let kmp_arm_err = plan_kmp_build_for_target(
            &kmp_dir,
            BuildConfiguration::Debug,
            EcosystemIosTarget::SimulatorArm64,
        )
        .unwrap_err();
        assert_eq!(kmp_arm_err.code(), ErrorCode::InvalidManifest);
        assert!(kmp_arm_err.message().contains("iosSimulatorArm64"));

        let kmp_arm_only = dir.path().join("kmp_arm_only");
        fs::create_dir_all(kmp_arm_only.join("shared")).unwrap();
        fs::write(
            kmp_arm_only.join("shared/build.gradle.kts"),
            "plugins { kotlin(\"multiplatform\") }\nkotlin { iosSimulatorArm64() }\n",
        )
        .unwrap();
        let kmp_x64_err = plan_kmp_build_for_target(
            &kmp_arm_only,
            BuildConfiguration::Debug,
            EcosystemIosTarget::SimulatorX86_64,
        )
        .unwrap_err();
        assert_eq!(kmp_x64_err.code(), ErrorCode::InvalidManifest);
        assert!(kmp_x64_err.message().contains("iosX64"));
    }

    #[test]
    fn rust_deployment_target_uses_nonempty_tauri_ios_version() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"mobile\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        for (config, expected) in [
            ("{}", "16.0"),
            (
                r#"{"bundle":{"iOS":{"minimumSystemVersion":"  "}}}"#,
                "16.0",
            ),
            (r#"{"bundle":{"iOS":{"minimumSystemVersion":17}}}"#, "16.0"),
            (
                r#"{"bundle":{"macOS":{"minimumSystemVersion":"13.0"}}}"#,
                "16.0",
            ),
            (
                r#"{"bundle":{"iOS":{"minimumSystemVersion":"17.4"}}}"#,
                "17.4",
            ),
        ] {
            fs::write(dir.path().join("tauri.conf.json"), config).unwrap();
            let plan = plan_rust_ios_build(
                dir.path(),
                BuildConfiguration::Debug,
                false,
                &dir.path().join("shims"),
                None,
            )
            .unwrap();
            assert_eq!(plan.darwin_env["IPHONEOS_DEPLOYMENT_TARGET"], expected);
            assert_eq!(plan.min_ios, expected);
        }
    }

    #[test]
    fn rust_deployment_target_respects_cargo_min_os() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("tauri.conf.json"),
            r#"{"bundle":{"iOS":{"minimumSystemVersion":"17.4"}}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"mobile\"\n[package.metadata.ios]\nmin-os = \"18.0\"\n",
        )
        .unwrap();
        let explicit = plan_rust_ios_build(
            dir.path(),
            BuildConfiguration::Debug,
            false,
            &dir.path().join("shims"),
            None,
        )
        .unwrap();
        assert_eq!(explicit.darwin_env["IPHONEOS_DEPLOYMENT_TARGET"], "18.0");
    }

    #[test]
    fn plans_rust_and_dotnet_for_simulator_targets() {
        let dir = TempDir::new().unwrap();
        let rs_dir = dir.path().join("rs_sim");
        fs::create_dir_all(rs_dir.join("src")).unwrap();
        fs::write(rs_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            rs_dir.join("Cargo.toml"),
            "[package]\nname = \"rs_sim\"\nversion = \"0.1.0\"\n[package.metadata.ios]\nbundle-id = \"dev.stackflip.rssim\"\n",
        )
        .unwrap();
        let rs_x64 = plan_rust_ios_build_for_target(
            &rs_dir,
            BuildConfiguration::Debug,
            EcosystemIosTarget::SimulatorX86_64,
            &dir.path().join("shims"),
            None,
        )
        .unwrap();
        assert_eq!(rs_x64.target_triple, "x86_64-apple-ios");
        assert!(
            rs_x64
                .darwin_env
                .contains_key("CARGO_TARGET_X86_64_APPLE_IOS_LINKER")
        );
        assert!(
            rs_x64.darwin_env["BINDGEN_EXTRA_CLANG_ARGS_x86_64_apple_ios"]
                .contains("--target=x86_64-apple-ios-simulator")
        );
        let rs_arm = plan_rust_ios_build_for_target(
            &rs_dir,
            BuildConfiguration::Debug,
            EcosystemIosTarget::SimulatorArm64,
            &dir.path().join("shims"),
            None,
        )
        .unwrap();
        assert_eq!(rs_arm.darwin_env["IPHONEOS_DEPLOYMENT_TARGET"], "16.0");
        assert_eq!(rs_arm.target_triple, "aarch64-apple-ios-sim");

        let dn_dir = dir.path().join("dn_sim");
        fs::create_dir_all(&dn_dir).unwrap();
        fs::write(
            dn_dir.join("Sim.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net10.0-ios</TargetFramework><PublishAot>true</PublishAot></PropertyGroup></Project>\n",
        )
        .unwrap();
        let dn_x64 = plan_dotnet_ios_build_for_target(
            &dn_dir,
            BuildConfiguration::Debug,
            EcosystemIosTarget::SimulatorX86_64,
            &dir.path().join("Xcode.app"),
        )
        .unwrap();
        assert_eq!(dn_x64.runtime_identifier, "iossimulator-x64");
        assert!(
            !dn_x64
                .dotnet_args
                .contains(&"-p:EnableCodeSigning=false".to_owned())
        );
        let dn_arm = plan_dotnet_ios_build_for_target(
            &dn_dir,
            BuildConfiguration::Debug,
            EcosystemIosTarget::SimulatorArm64,
            &dir.path().join("Xcode.app"),
        )
        .unwrap();
        assert_eq!(dn_arm.runtime_identifier, "iossimulator-arm64");
    }

    #[test]
    fn tauri_custom_protocol_applies_only_to_release_with_tauri_dep() {
        let dir = TempDir::new().unwrap();
        let shims = dir.path().join("shims");

        let with_tauri = dir.path().join("with_tauri");
        fs::create_dir_all(with_tauri.join("src-tauri")).unwrap();
        fs::write(
            with_tauri.join("src-tauri/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[lib]\ncrate-type = [\"staticlib\"]\n[dependencies]\ntauri = \"2.0\"\n",
        )
        .unwrap();
        fs::write(
            with_tauri.join("src-tauri/tauri.conf.json"),
            r#"{"productName":"App","identifier":"dev.example.app"}"#,
        )
        .unwrap();

        let debug_plan =
            plan_rust_ios_build(&with_tauri, BuildConfiguration::Debug, false, &shims, None)
                .unwrap();
        assert!(
            !debug_plan
                .cargo_args
                .iter()
                .any(|a| a.contains("tauri/custom-protocol"))
        );

        let rel_plan = plan_rust_ios_build(
            &with_tauri,
            BuildConfiguration::Release,
            false,
            &shims,
            None,
        )
        .unwrap();
        assert!(
            rel_plan
                .cargo_args
                .iter()
                .any(|a| a == "tauri/custom-protocol")
        );

        let no_tauri_dep = dir.path().join("no_tauri_dep");
        fs::create_dir_all(no_tauri_dep.join("src-tauri")).unwrap();
        fs::write(
            no_tauri_dep.join("src-tauri/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[lib]\ncrate-type = [\"staticlib\"]\n",
        )
        .unwrap();
        fs::write(
            no_tauri_dep.join("src-tauri/tauri.conf.json"),
            r#"{"productName":"App","identifier":"dev.example.app"}"#,
        )
        .unwrap();

        let standalone_rel = plan_rust_ios_build(
            &no_tauri_dep,
            BuildConfiguration::Release,
            false,
            &shims,
            None,
        )
        .unwrap();
        assert!(
            !standalone_rel
                .cargo_args
                .iter()
                .any(|a| a.contains("tauri/custom-protocol"))
        );
    }

    #[test]
    fn parses_target_scoped_podfile_pods_with_nested_ruby_blocks() {
        let podfile = r"
def ccache_enabled?(props)
  return true if props['ccache'] == 'true'
  false
end

platform :ios, '16.4'

target 'AlbyGo' do
  use_frameworks! :linkage => props['linkage'].to_sym if props['linkage']
  if ENV['USE_COMMUNITY'] == '1'
    config = ['a']
  else
    config = ['b']
  end
  pod 'OpenSSL-Universal'
  pod 'PinnedPod', '~> 3.6', :modular_headers => true
  pod 'LocalPod', :path => '../local'
  # pod 'CommentedOut'
  pod 'RangePod', '>= 1.0', '< 2.0'
  pod 'OpenSSL-Universal'

  post_install do |installer|
    react_native_post_install(installer)
  end
  pod 'AfterPostInstall', '1.2.3'
end

target 'NotificationServiceExtension' do
  pod 'OpenSSL-Universal'
  pod('QuotedPod', git: 'https://example.com/repo.git')
end
";
        let parsed = parse_podfile_target_pods(podfile).unwrap();
        assert_eq!(
            parsed.get("AlbyGo"),
            Some(&vec![
                PodfilePodDep {
                    name: "OpenSSL-Universal".to_owned(),
                    requirements: vec![],
                    conditional: false,
                },
                PodfilePodDep {
                    name: "PinnedPod".to_owned(),
                    requirements: vec!["~> 3.6".to_owned()],
                    conditional: false,
                },
                PodfilePodDep {
                    name: "RangePod".to_owned(),
                    requirements: vec![">= 1.0".to_owned(), "< 2.0".to_owned()],
                    conditional: false,
                },
                PodfilePodDep {
                    name: "AfterPostInstall".to_owned(),
                    requirements: vec!["1.2.3".to_owned()],
                    conditional: false,
                },
            ])
        );
        assert_eq!(
            parsed.get("NotificationServiceExtension"),
            Some(&vec![
                PodfilePodDep {
                    name: "OpenSSL-Universal".to_owned(),
                    requirements: vec![],
                    conditional: false,
                },
                PodfilePodDep {
                    name: "QuotedPod".to_owned(),
                    requirements: vec![],
                    conditional: false,
                },
            ])
        );
    }
}
