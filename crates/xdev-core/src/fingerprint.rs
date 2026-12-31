//! Content-hashed Native Fingerprint engine and atomic build-cache index (ADR-003).
//!
//! Hashes all native-affecting inputs (manifests, lockfiles, `ios/` sources, `.nitro/app/`,
//! configuration, and toolchain identity) while ignoring pure JS/TS application screens so
//! JavaScript-only edits hit cache and skip SwiftPM recompilation automatically.

use crate::overlay::{StagedFile, retry_interrupted};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{ErrorCode, XdevError};
use crate::model::{BuildConfiguration, BundlerPolicy, ProjectKind};

/// Shared physical-device Debug startup source. Include changes in the native cache key.
pub const METRO_STARTUP_SOURCE: &str = include_str!("metro_startup.m");

/// Canonical native fingerprint schema tag.
const FINGERPRINT_SCHEMA: &str = "xdev-native-fingerprint-v5";

/// Maximum number of native files hashed into one fingerprint.
pub const FINGERPRINT_FILES_MAX: usize = 32_768;

/// Maximum cache index JSON file size (4 MiB).
const CACHE_INDEX_BYTES_MAX: u64 = 4 * 1024 * 1024;

/// Maximum `package.json` size read for canonical native-subset hashing (4 MiB).
const PACKAGE_JSON_BYTES_MAX: u64 = 4 * 1024 * 1024;

/// Fixed streaming read buffer for hashing files (32 KiB, heap-allocated).
const HASH_BUFFER_BYTES: usize = 32 * 1024;

/// Minimum collected native input files required to fan out per-file hashing across worker threads.
const PARALLEL_HASH_MIN_FILES: usize = 16;

/// Maximum bounded worker threads spawned when parallelizing native fingerprint file hashing.
const FINGERPRINT_HASH_WORKERS_MAX: usize = 8;

/// Native-affecting keys extracted canonically from `package.json`.
const NATIVE_PACKAGE_JSON_KEYS: [&str; 11] = [
    "dependencies",
    "devDependencies",
    "expo",
    "name",
    "optionalDependencies",
    "overrides",
    "peerDependencies",
    "pnpm",
    "react-native",
    "resolutions",
    "version",
];

/// Root-level manifest and lockfile names that affect native iOS builds.
const ROOT_NATIVE_FILES: [&str; 17] = [
    "app.json",
    "app.config.js",
    "app.config.ts",
    "app.config.cjs",
    "app.config.mjs",
    "eas.json",
    "nitro.json",
    "Package.swift",
    "react-native.config.js",
    "react-native.config.ts",
    "react-native.config.cjs",
    "react-native.config.mjs",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "package-lock.json",
    "yarn.lock",
    "bun.lock",
];

/// Lockfile names checked in parent workspace directories for monorepo projects.
const WORKSPACE_LOCKFILES: [&str; 4] = [
    "pnpm-lock.yaml",
    "bun.lock",
    "yarn.lock",
    "package-lock.json",
];

/// Maximum parent directories traversed upward when searching for a monorepo lockfile.
const WORKSPACE_PARENT_DEPTH_MAX: usize = 3;

/// Directories skipped inside native trees (generated caches or non-iOS/PM subtrees).
const SKIPPED_NATIVE_DIRS: [&str; 11] = [
    "Pods",
    "build",
    ".build",
    "DerivedData",
    "xcuserdata",
    "target",
    ".gradle",
    ".kotlin",
    "node_modules",
    "android",
    ".git",
];

/// Root-level manifest files relevant to Stage 5.1 multi-framework iOS builds.
const ECOSYSTEM_ROOT_FILES: [&str; 21] = [
    "pubspec.yaml",
    "pubspec.lock",
    "Podfile",
    "Podfile.lock",
    "Cartfile",
    "Cartfile.resolved",
    "Cargo.toml",
    "Cargo.lock",
    "Dioxus.toml",
    "tauri.conf.json",
    "build.gradle.kts",
    "build.gradle",
    "settings.gradle.kts",
    "settings.gradle",
    "gradle.properties",
    "project.yml",
    "project.yaml",
    "Project.swift",
    "Workspace.swift",
    "Tuist.swift",
    "Package.resolved",
];

/// Non-file inputs folded into a [`NativeFingerprint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FingerprintContext {
    /// Detected project kind (`expo`, `bare_react_native`, `nitro_ui`, `swift_package`).
    pub kind: ProjectKind,
    /// Active build configuration (`Debug` or `Release`).
    pub configuration: BuildConfiguration,
    /// Optional target triple override for simulator vs device builds (for example `x86_64-apple-ios-simulator`).
    pub target_triple: Option<String>,
    /// Optional Xcode scheme override.
    pub scheme: Option<String>,
    /// Optional Metro dev server port baked into dev builds.
    pub metro_port: Option<u16>,
    /// Optional advertised packager host override.
    pub packager_host: Option<String>,
    /// Optional bundler lifecycle policy (`Start` / `Skip`).
    pub bundler_policy: Option<BundlerPolicy>,
    /// Optional Swift compiler version banner.
    pub swift_version: Option<String>,
    /// Optional Darwin SDK version string.
    pub darwin_sdk_version: Option<String>,
    /// Optional `xdev` binary version.
    pub xdev_version: Option<String>,
    /// Optional `xtool` binary version.
    pub xtool_version: Option<String>,
    /// Sorted excluded module names (for example standalone dev-client exclusions).
    pub excluded_modules: Vec<String>,
    /// Additional project-relative native directories to hash (for example NitroUI root `.xcodeproj`).
    pub extra_native_dirs: Vec<PathBuf>,
}

/// Returns the isolated per-fingerprint `.app` artifact directory under `build_root`.
#[must_use]
pub fn fingerprint_app_dir(build_root: &Path, fingerprint_sha256: &str) -> PathBuf {
    let short_fp = fingerprint_sha256.get(..16).unwrap_or(fingerprint_sha256);
    build_root.join("apps").join(short_fp)
}

/// Deterministic content-hash output for an Application Project's native inputs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NativeFingerprint {
    /// Lowercase 64-character SHA-256 hex digest.
    pub sha256: String,
    /// Number of native files included in the digest.
    pub files_hashed: usize,
    /// Build configuration covered by this fingerprint.
    pub configuration: BuildConfiguration,
    /// Project kind covered by this fingerprint.
    pub kind: ProjectKind,
}

/// Cached build product record keyed by [`NativeFingerprint::sha256`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct CachedBuildEntry {
    /// Matching 64-character SHA-256 fingerprint.
    pub fingerprint: String,
    /// App target name (for example `Harbour`).
    pub app_name: String,
    /// App bundle identifier.
    pub bundle_identifier: String,
    /// Path to the verified `.app` bundle on disk.
    pub app_bundle_path: PathBuf,
    /// Whether the cached bundle itself is signed. Device bundles stay unsigned because `xtool`
    /// signs a staged copy on every install; simulator bundles carry an ad-hoc signature.
    #[serde(default)]
    pub signed: bool,
}

/// Persistent cache index stored at `<project_dir>/.xdev/build/fingerprint-cache.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct NativeBuildCache {
    /// Cached build entries keyed by fingerprint hex string.
    pub entries: BTreeMap<String, CachedBuildEntry>,
}

impl NativeBuildCache {
    /// Loads the cache index from `path`, returning an empty cache if the file does not yet exist.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when an existing cache file exceeds bounds or contains invalid JSON.
    pub fn load_or_empty(path: &Path) -> Result<Self, XdevError> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
        let len = file
            .metadata()
            .map_err(|err| XdevError::io(path, &err))?
            .len();
        if len > CACHE_INDEX_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("fingerprint cache exceeds {CACHE_INDEX_BYTES_MAX} bytes"),
            ));
        }
        let mut bytes = Vec::new();
        file.take(CACHE_INDEX_BYTES_MAX.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| XdevError::io(path, &err))?;
        serde_json::from_slice(&bytes).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "invalid fingerprint cache JSON at {}: {err}",
                    path.display()
                ),
            )
        })
    }

    /// Returns a verified cache hit only if the recorded `.app` directory still exists on disk.
    #[must_use]
    pub fn lookup_valid(&self, fingerprint_sha256: &str) -> Option<&CachedBuildEntry> {
        self.lookup_valid_for(fingerprint_sha256, false)
    }

    /// Returns a verified cache hit, requiring a signed entry when `require_signed` is `true`.
    #[must_use]
    pub fn lookup_valid_for(
        &self,
        fingerprint_sha256: &str,
        require_signed: bool,
    ) -> Option<&CachedBuildEntry> {
        let entry = self.entries.get(fingerprint_sha256)?;
        if entry.fingerprint != fingerprint_sha256 || (require_signed && !entry.signed) {
            return None;
        }
        if entry.app_bundle_path.is_dir() && entry.app_bundle_path.join("Info.plist").is_file() {
            Some(entry)
        } else {
            None
        }
    }

    /// Atomically persists the cache index to `path` (write sibling temp, `sync_all`, rename).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] on serialization or filesystem failure.
    pub fn save_atomic(&self, path: &Path) -> Result<(), XdevError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
        }
        let json = serde_json::to_vec_pretty(self).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed serializing fingerprint cache: {err}"),
            )
        })?;
        if json.len() as u64 > CACHE_INDEX_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                "fingerprint cache too large",
            ));
        }
        StagedFile::write(path, &json)
    }
}

/// Computes the deterministic SHA-256 [`NativeFingerprint`] for `project_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] if `project_dir` is unreadable or a native file cannot be read.
pub fn compute_native_fingerprint(
    project_dir: &Path,
    ctx: &FingerprintContext,
) -> Result<NativeFingerprint, XdevError> {
    if !project_dir.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "project directory does not exist: {}",
                project_dir.display()
            ),
        ));
    }

    let mut hasher = Sha256::new();
    hash_context_header(&mut hasher, ctx);

    let files = collect_native_input_files(project_dir, ctx.kind, &ctx.extra_native_dirs)?;
    let mut files_hashed = 0usize;
    let pkg_json = project_dir.join("package.json");
    if pkg_json.is_file() {
        hash_package_json_native_subset(&mut hasher, &pkg_json)?;
        files_hashed = files_hashed.saturating_add(1);
    }
    let digests = digest_files_parallel(&files)?;
    for ((rel_key, _), (len, digest)) in files.iter().zip(digests) {
        hash_tagged_str(&mut hasher, "file", rel_key);
        hasher.update(len.to_le_bytes());
        hasher.update(digest);
        files_hashed = files_hashed.saturating_add(1);
    }

    Ok(NativeFingerprint {
        sha256: hex_lower(&hasher.finalize()),
        files_hashed,
        configuration: ctx.configuration,
        kind: ctx.kind,
    })
}

fn hash_context_header(hasher: &mut Sha256, ctx: &FingerprintContext) {
    hash_tagged_str(hasher, "schema", FINGERPRINT_SCHEMA);
    // Invalidate old catalogs even for local builds sharing a preview version.
    hash_tagged_str(hasher, "actool", "2");
    hash_tagged_str(hasher, "kind", &format!("{:?}", ctx.kind));
    hash_tagged_str(hasher, "config", &format!("{:?}", ctx.configuration));
    if let Some(triple) = &ctx.target_triple {
        hash_tagged_str(hasher, "target_triple", triple);
    }
    hash_tagged_str(hasher, "scheme", ctx.scheme.as_deref().unwrap_or("none"));
    let port_str = ctx
        .metro_port
        .map_or_else(|| "none".to_owned(), |p| p.to_string());
    hash_tagged_str(hasher, "metro_port", &port_str);
    hash_tagged_str(
        hasher,
        "packager_host",
        ctx.packager_host.as_deref().unwrap_or("none"),
    );
    let bundler_str = ctx
        .bundler_policy
        .map_or_else(|| "none".to_owned(), |b| format!("{b:?}"));
    hash_tagged_str(hasher, "bundler_policy", &bundler_str);
    if matches!(ctx.kind, ProjectKind::Expo | ProjectKind::BareReactNative)
        && ctx.configuration == BuildConfiguration::Debug
        && ctx.bundler_policy == Some(BundlerPolicy::Start)
        && ctx.target_triple.is_none()
    {
        hash_tagged_str(hasher, "metro_startup", METRO_STARTUP_SOURCE);
    }
    hash_tagged_str(
        hasher,
        "swift",
        ctx.swift_version.as_deref().unwrap_or("none"),
    );
    hash_tagged_str(
        hasher,
        "sdk",
        ctx.darwin_sdk_version.as_deref().unwrap_or("none"),
    );
    hash_tagged_str(
        hasher,
        "xdev_version",
        ctx.xdev_version.as_deref().unwrap_or("none"),
    );
    hash_tagged_str(
        hasher,
        "xtool_version",
        ctx.xtool_version.as_deref().unwrap_or("none"),
    );
    let mut sorted_ex = ctx.excluded_modules.clone();
    sorted_ex.sort();
    for item in &sorted_ex {
        hash_tagged_str(hasher, "exclude", item);
    }
}

fn hash_package_json_native_subset(hasher: &mut Sha256, path: &Path) -> Result<(), XdevError> {
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let mut raw = Vec::new();
    file.take(PACKAGE_JSON_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|err| XdevError::io(path, &err))?;
    if raw.len() as u64 > PACKAGE_JSON_BYTES_MAX {
        hash_tagged_str(hasher, "file", "package.json");
        let (len, digest) = digest_single_file(path, &mut vec![0; HASH_BUFFER_BYTES])?;
        hasher.update(len.to_le_bytes());
        hasher.update(digest);
    } else if let Ok(serde_json::Value::Object(mut map)) = serde_json::from_slice(&raw) {
        map.retain(|key, _| NATIVE_PACKAGE_JSON_KEYS.contains(&key.as_str()));
        let mut subset = serde_json::Value::Object(map);
        subset.sort_all_objects();
        let encoded = serde_json::to_vec(&subset).unwrap_or(raw);
        hash_tagged_str(
            hasher,
            "package_json_native_subset",
            &String::from_utf8_lossy(&encoded),
        );
    } else {
        // Preserve the raw-file digest for malformed manifests without reopening them.
        hash_tagged_str(hasher, "file", "package.json");
        hasher.update((raw.len() as u64).to_le_bytes());
        hasher.update(Sha256::digest(raw));
    }
    Ok(())
}

fn collect_native_input_files(
    project_dir: &Path,
    kind: ProjectKind,
    extra_dirs: &[PathBuf],
) -> Result<Vec<(String, PathBuf)>, XdevError> {
    let mut files = Vec::new();
    let mut has_local_lockfile = false;
    for name in ROOT_NATIVE_FILES {
        let p = project_dir.join(name);
        if p.is_file() {
            if WORKSPACE_LOCKFILES.contains(&name) {
                has_local_lockfile = true;
            }
            files.push((name.to_owned(), p));
        }
    }
    collect_ecosystem_root_files(project_dir, kind, &mut files);
    collect_parent_workspace_inputs(project_dir, has_local_lockfile, &mut files)?;

    let mut scan_roots = vec![
        project_dir.join("ios"),
        project_dir.join(".nitro/app"),
        project_dir.join(".nitro/native"),
        project_dir.join("patches"),
    ];
    append_ecosystem_scan_roots(project_dir, kind, &mut scan_roots);
    discover_root_xcode_native_dirs(project_dir, &mut scan_roots)?;
    for extra in extra_dirs {
        let abs = if extra.is_absolute() {
            extra.clone()
        } else {
            project_dir.join(extra)
        };
        scan_roots.push(abs);
    }

    walk_native_dirs(project_dir, scan_roots, None, &mut files)?;

    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);
    if files.len() > FINGERPRINT_FILES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("native fingerprint input count exceeded {FINGERPRINT_FILES_MAX} files"),
        ));
    }
    Ok(files)
}

fn collect_ecosystem_root_files(
    project_dir: &Path,
    kind: ProjectKind,
    files: &mut Vec<(String, PathBuf)>,
) {
    for name in ECOSYSTEM_ROOT_FILES {
        let p = project_dir.join(name);
        if p.is_file() {
            files.push((name.to_owned(), p));
        }
    }
    if project_dir.join("fastlane/Fastfile").is_file() {
        files.push((
            "fastlane/Fastfile".to_owned(),
            project_dir.join("fastlane/Fastfile"),
        ));
    }
    if kind == ProjectKind::XcodeProject {
        collect_xcode_generator_specs(project_dir, files);
    }
    if kind == ProjectKind::DotnetIos {
        collect_dotnet_fingerprint_files(project_dir, files);
    } else if kind == ProjectKind::RustIos {
        collect_rust_root_files(project_dir, files);
    }
}

fn collect_dotnet_fingerprint_files(project_dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    collect_bounded_matching_files(
        project_dir,
        project_dir,
        0,
        2,
        &["csproj", "cs"],
        &[
            "Info.plist",
            "Entitlements.plist",
            "Directory.Build.props",
            "Directory.Build.targets",
            "Directory.Packages.props",
            "global.json",
        ],
        files,
    );
    let mut cursor = project_dir.parent();
    for depth in 1..=WORKSPACE_PARENT_DEPTH_MAX {
        let Some(dir) = cursor else {
            break;
        };
        for name in [
            "Directory.Build.props",
            "Directory.Build.targets",
            "Directory.Packages.props",
        ] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                files.push((format!("dotnet-up-{depth}/{name}"), candidate));
            }
        }
        cursor = dir.parent();
    }
}

fn collect_rust_root_files(project_dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    if let Ok(entries) = fs::read_dir(project_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("rs")) {
                let key = entry.file_name().to_string_lossy().into_owned();
                files.push((key, p));
            }
        }
    }
}

fn collect_bounded_matching_files(
    base_dir: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    exts: &[&str],
    exact_names: &[&str],
    files: &mut Vec<(String, PathBuf)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if files.len() >= FINGERPRINT_FILES_MAX {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if depth < max_depth
                && !SKIPPED_NATIVE_DIRS.contains(&name_str.as_ref())
                && name_str != "bin"
                && name_str != "obj"
            {
                collect_bounded_matching_files(
                    base_dir,
                    &path,
                    depth + 1,
                    max_depth,
                    exts,
                    exact_names,
                    files,
                );
            }
        } else if path.is_file() {
            let matches_ext = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| exts.iter().any(|want| e.eq_ignore_ascii_case(want)));
            let matches_name = exact_names.contains(&name_str.as_ref());
            if matches_ext || matches_name {
                let rel = path
                    .strip_prefix(base_dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                files.push((rel, path));
            }
        }
    }
}

fn append_ecosystem_scan_roots(
    project_dir: &Path,
    kind: ProjectKind,
    scan_roots: &mut Vec<PathBuf>,
) {
    match kind {
        ProjectKind::Expo | ProjectKind::BareReactNative => {
            scan_roots.push(project_dir.join("modules"));
            scan_roots.push(project_dir.join("plugins"));
            scan_roots.push(project_dir.join("deps"));
        }
        ProjectKind::NitroUi => {
            scan_roots.push(project_dir.join("Modules"));
            scan_roots.push(project_dir.join("modules"));
        }
        ProjectKind::Flutter => scan_roots.push(project_dir.join("lib")),
        ProjectKind::KotlinMultiplatform => {
            scan_roots.push(project_dir.join("shared"));
            scan_roots.push(project_dir.join("composeApp"));
            scan_roots.push(project_dir.join("gradle"));
            scan_roots.push(project_dir.join("iosApp"));
            scan_roots.push(project_dir.join("ios-app"));
            scan_roots.push(project_dir.join("common"));
        }
        ProjectKind::RustIos => {
            scan_roots.push(project_dir.join("src"));
            scan_roots.push(project_dir.join("src-tauri"));
            scan_roots.push(project_dir.join("assets"));
            if let Some(crate_dir) = crate::ecosystem::resolve_rust_ios_crate_dir(project_dir)
                && crate_dir != project_dir
            {
                scan_roots.push(crate_dir);
            }
        }
        ProjectKind::DotnetIos => {
            scan_roots.push(project_dir.join("Platforms"));
            scan_roots.push(project_dir.join("Resources"));
        }
        ProjectKind::XcodeProject => {
            scan_roots.push(project_dir.join("fastlane"));
            scan_roots.push(project_dir.join("Tuist"));
        }
        ProjectKind::SwiftPackage => {
            scan_roots.push(project_dir.join("Sources"));
        }
    }
}

fn collect_xcode_generator_specs(project_dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(project_dir) else {
        return;
    };
    for entry in entries.take(256).flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && name.starts_with("project-")
            && Path::new(name).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml")
            })
        {
            files.push((name.to_owned(), p));
        }
    }
}

fn collect_parent_workspace_inputs(
    project_dir: &Path,
    has_local_lockfile: bool,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<(), XdevError> {
    let mut found_lock = has_local_lockfile;
    let mut cursor = project_dir.parent();
    for depth in 1..=WORKSPACE_PARENT_DEPTH_MAX {
        let Some(dir) = cursor else {
            break;
        };
        let workspace_yaml = dir.join("pnpm-workspace.yaml");
        let mut is_workspace = workspace_yaml.is_file();
        if is_workspace {
            files.push((
                format!("workspace-up-{depth}/pnpm-workspace.yaml"),
                workspace_yaml,
            ));
        }
        for lock_name in WORKSPACE_LOCKFILES {
            let candidate = dir.join(lock_name);
            if candidate.is_file() {
                is_workspace = true;
                if !found_lock {
                    files.push((format!("workspace-up-{depth}/{lock_name}"), candidate));
                    found_lock = true;
                }
                break;
            }
        }
        let patches_dir = dir.join("patches");
        if is_workspace && patches_dir.is_dir() {
            let prefix = format!("workspace-up-{depth}");
            walk_native_dirs(dir, vec![patches_dir], Some(&prefix), files)?;
        }
        cursor = dir.parent();
    }
    Ok(())
}

fn discover_root_xcode_native_dirs(
    project_dir: &Path,
    scan_roots: &mut Vec<PathBuf>,
) -> Result<(), XdevError> {
    let entries = fs::read_dir(project_dir).map_err(|err| XdevError::io(project_dir, &err))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(project_dir, &err))?;
        let path = entry.path();
        if path.extension().is_some_and(|e| {
            e.eq_ignore_ascii_case("xcodeproj") || e.eq_ignore_ascii_case("xcworkspace")
        }) && path.is_dir()
        {
            if let Some(stem) = path.file_stem() {
                let sibling_src = project_dir.join(stem);
                if sibling_src.is_dir() {
                    scan_roots.push(sibling_src);
                }
            }
            scan_roots.push(path);
        }
    }
    Ok(())
}

fn walk_native_dirs(
    base_dir: &Path,
    roots: Vec<PathBuf>,
    key_prefix: Option<&str>,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), XdevError> {
    // A configured Xcode project may also be discovered at the root or under ios/.
    let roots: BTreeSet<_> = roots.into_iter().filter(|root| root.is_dir()).collect();
    let mut stack: Vec<_> = roots.iter().cloned().collect();
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(&dir, &err))?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if SKIPPED_NATIVE_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            let path = entry.path();
            let ft = entry
                .file_type()
                .map_err(|err| XdevError::io(&path, &err))?;
            if ft.is_dir() {
                if !roots.contains(&path) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let rel_base = path
                .strip_prefix(base_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let rel = match key_prefix {
                Some(prefix) => format!("{prefix}/{rel_base}"),
                None => rel_base,
            };
            out.push((rel, path));
            if out.len() > FINGERPRINT_FILES_MAX {
                return Err(XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    format!(
                        "native fingerprint input count exceeded {FINGERPRINT_FILES_MAX} files"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn hash_tagged_str(hasher: &mut Sha256, tag: &str, value: &str) {
    hasher.update(tag.as_bytes());
    hasher.update([0u8]);
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update([0xffu8]);
}

fn digest_single_file(path: &Path, buf: &mut [u8]) -> Result<(u64, [u8; 32]), XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let len = file
        .metadata()
        .map_err(|err| XdevError::io(path, &err))?
        .len();
    let mut file_hasher = Sha256::new();
    loop {
        let read = retry_interrupted(|| file.read(buf)).map_err(|err| XdevError::io(path, &err))?;
        if read == 0 {
            break;
        }
        if let Some(slice) = buf.get(..read) {
            file_hasher.update(slice);
        }
    }
    Ok((len, file_hasher.finalize().into()))
}

type FileDigestResult = Result<Vec<(u64, [u8; 32])>, XdevError>;

fn parallel_hash_workers(file_count: usize) -> usize {
    if file_count < PARALLEL_HASH_MIN_FILES {
        return 1;
    }
    let avail = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    avail.clamp(1, FINGERPRINT_HASH_WORKERS_MAX).min(file_count)
}

fn digest_files_parallel(files: &[(String, PathBuf)]) -> Result<Vec<(u64, [u8; 32])>, XdevError> {
    let workers = parallel_hash_workers(files.len());
    if workers <= 1 {
        let mut buf = vec![0u8; HASH_BUFFER_BYTES].into_boxed_slice();
        return files
            .iter()
            .map(|(_, path)| digest_single_file(path, &mut buf))
            .collect();
    }
    let chunk_size = files.len().div_ceil(workers);
    let chunk_results: Vec<FileDigestResult> = std::thread::scope(|scope| {
        let handles: Vec<_> = files
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    let mut buf = vec![0u8; HASH_BUFFER_BYTES].into_boxed_slice();
                    let mut out = Vec::with_capacity(chunk.len());
                    for (_, path) in chunk {
                        out.push(digest_single_file(path, &mut buf)?);
                    }
                    Ok(out)
                })
            })
            .collect();
        let mut joined = Vec::with_capacity(handles.len());
        for handle in handles {
            let chunk_res = handle.join().unwrap_or_else(|_| {
                Err(XdevError::new(
                    ErrorCode::IoError,
                    "native fingerprint worker thread terminated unexpectedly",
                ))
            });
            joined.push(chunk_res);
        }
        joined
    });
    let mut ordered = Vec::with_capacity(files.len());
    for chunk in chunk_results {
        ordered.extend(chunk?);
    }
    Ok(ordered)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &b in bytes {
        let hi = usize::from(b >> 4);
        let lo = usize::from(b & 0x0f);
        if let (Some(&c1), Some(&c2)) = (HEX.get(hi), HEX.get(lo)) {
            out.push(char::from(c1));
            out.push(char::from(c2));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn js_screen_edits_preserve_fingerprint_while_native_edits_invalidate_it() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("ios/Demo")).unwrap();
        fs::create_dir_all(dir.path().join("patches")).unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name": "demo", "scripts": {"start": "expo start"}, "dependencies": {"expo": "58.0.26"}}"#,
        )
        .unwrap();
        fs::write(dir.path().join("ios/Demo/AppDelegate.swift"), "// v1\n").unwrap();
        fs::write(dir.path().join("src/App.tsx"), "export default () => 1;\n").unwrap();

        let mut ctx = FingerprintContext {
            kind: ProjectKind::Expo,
            configuration: BuildConfiguration::Debug,
            target_triple: None,
            scheme: None,
            metro_port: Some(8081),
            packager_host: None,
            bundler_policy: Some(BundlerPolicy::Start),
            swift_version: Some("6.4".to_owned()),
            darwin_sdk_version: Some("27.0".to_owned()),
            xdev_version: Some("0.1.0".to_owned()),
            xtool_version: Some("1.24.0".to_owned()),
            excluded_modules: Vec::new(),
            extra_native_dirs: Vec::new(),
        };

        let fp1 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_eq!(fp1.sha256.len(), 64);

        // Pure JS screen edit AND package.json scripts-only edit: fingerprint MUST NOT change.
        fs::write(dir.path().join("src/App.tsx"), "export default () => 2;\n").unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name": "demo", "scripts": {"start": "expo start --lan"}, "dependencies": {"expo": "58.0.26"}}"#,
        )
        .unwrap();
        let fp2 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_eq!(fp1.sha256, fp2.sha256);

        // Adding a patch file invalidates fingerprint cleanly.
        fs::write(dir.path().join("patches/fix.patch"), "diff --git a b\n").unwrap();
        let fp_patch = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_ne!(fp1.sha256, fp_patch.sha256);

        // Changing target_triple separates device and simulator cache keys.
        ctx.target_triple = Some("x86_64-apple-ios-simulator".to_owned());
        let fp_sim = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_ne!(fp_patch.sha256, fp_sim.sha256);
        ctx.target_triple = None;

        // Native Swift edit: fingerprint MUST change.
        fs::write(dir.path().join("ios/Demo/AppDelegate.swift"), "// v2\n").unwrap();
        let fp3 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_ne!(fp_patch.sha256, fp3.sha256);

        assert_eq!(
            fingerprint_app_dir(Path::new("/tmp/build"), "0123456789abcdefdeadbeef"),
            PathBuf::from("/tmp/build/apps/0123456789abcdef")
        );
    }

    #[test]
    fn cache_roundtrip_verifies_app_bundle_existence() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("Info.plist"), "<plist/>").unwrap();

        let cache_path = dir.path().join("fingerprint-cache.json");
        let mut cache = NativeBuildCache::default();
        cache.entries.insert(
            "abc123".to_owned(),
            CachedBuildEntry {
                fingerprint: "abc123".to_owned(),
                app_name: "Demo".to_owned(),
                bundle_identifier: "dev.demo".to_owned(),
                app_bundle_path: app_dir.clone(),
                signed: false,
            },
        );
        cache.save_atomic(&cache_path).unwrap();

        let loaded = NativeBuildCache::load_or_empty(&cache_path).unwrap();
        assert!(loaded.lookup_valid("abc123").is_some());
        assert!(loaded.lookup_valid_for("abc123", false).is_some());
        assert!(loaded.lookup_valid_for("abc123", true).is_none());

        // Edits inside `.nitro/native` invalidate NitroUI native fingerprints.
        let nitro_dir = dir.path().join(".nitro/native/nitro-ui-runtime");
        fs::create_dir_all(&nitro_dir).unwrap();
        let nitro_ctx = FingerprintContext {
            kind: ProjectKind::NitroUi,
            configuration: BuildConfiguration::Debug,
            target_triple: None,
            scheme: None,
            metro_port: Some(8081),
            packager_host: None,
            bundler_policy: Some(BundlerPolicy::Start),
            swift_version: None,
            darwin_sdk_version: None,
            xdev_version: None,
            xtool_version: None,
            excluded_modules: Vec::new(),
            extra_native_dirs: Vec::new(),
        };
        fs::write(nitro_dir.join("Runtime.swift"), "// v1\n").unwrap();
        let nfp1 = compute_native_fingerprint(dir.path(), &nitro_ctx).unwrap();
        fs::write(nitro_dir.join("Runtime.swift"), "// v2\n").unwrap();
        let nfp2 = compute_native_fingerprint(dir.path(), &nitro_ctx).unwrap();
        assert_ne!(nfp1.sha256, nfp2.sha256);

        // Removing Info.plist invalidates the cache hit automatically.
        fs::remove_file(app_dir.join("Info.plist")).unwrap();
        assert!(loaded.lookup_valid("abc123").is_none());
    }

    fn minimal_ctx(kind: ProjectKind) -> FingerprintContext {
        FingerprintContext {
            kind,
            configuration: BuildConfiguration::Debug,
            target_triple: None,
            scheme: None,
            metro_port: None,
            packager_host: None,
            bundler_policy: None,
            swift_version: None,
            darwin_sdk_version: None,
            xdev_version: None,
            xtool_version: None,
            excluded_modules: Vec::new(),
            extra_native_dirs: Vec::new(),
        }
    }

    #[test]
    fn overlapping_inputs_preserve_cache_hits_and_same_size_edits_invalidate_them() {
        let dir = TempDir::new().unwrap();
        let project = dir.path();
        let native = project.join("ios/App.xcodeproj");
        fs::create_dir_all(&native).unwrap();
        let source = native.join("project.pbxproj");
        fs::write(&source, "one").unwrap();
        let pkg = project.join("package.json");
        fs::write(&pkg, r#"{"expo":{"nested":{"b":1,"a":2}}}"#).unwrap();
        let mut ctx = minimal_ctx(ProjectKind::NitroUi);
        let compute = |ctx: &FingerprintContext| compute_native_fingerprint(project, ctx).unwrap();
        let original = compute(&ctx);
        assert_eq!(original.files_hashed, 2);
        ctx.extra_native_dirs = vec![native, "ios".into(), "ios/App.xcodeproj".into()];
        fs::write(&pkg, r#"{"expo":{"nested":{"a":2,"b":1}}}"#).unwrap();
        assert_eq!(compute(&ctx), original);
        fs::write(&source, "two").unwrap();
        let edited = compute(&ctx);
        assert_ne!(edited.sha256, original.sha256);
        fs::write(&pkg, r#"{"expo":{"nested":{"a":3,"b":1}}}"#).unwrap();
        assert_ne!(compute(&ctx).sha256, edited.sha256);
        fs::write(&pkg, b"{bad").unwrap();
        let invalid = compute(&ctx);
        fs::write(&pkg, b"{sad").unwrap();
        assert_ne!(compute(&ctx).sha256, invalid.sha256);
    }

    #[test]
    fn expo_fingerprint_hashes_local_modules_plugins_deps_and_pnpm_workspace_while_skipping_android()
     {
        let root = TempDir::new().unwrap();
        let app = root.path().join("apps/mobile");
        fs::create_dir_all(app.join("modules/local-mod/ios")).unwrap();
        fs::create_dir_all(app.join("modules/local-mod/android")).unwrap();
        fs::create_dir_all(app.join("modules/local-mod/node_modules/nested")).unwrap();
        fs::create_dir_all(app.join("plugins")).unwrap();
        fs::create_dir_all(app.join("deps")).unwrap();
        fs::create_dir_all(app.join("src")).unwrap();

        fs::write(
            root.path().join("pnpm-workspace.yaml"),
            "catalog:\n  react: 19.3.0\n",
        )
        .unwrap();
        fs::write(
            app.join("package.json"),
            r#"{"name":"mobile","dependencies":{"expo":"58.0.26"}}"#,
        )
        .unwrap();
        fs::write(app.join("modules/local-mod/ios/Mod.swift"), "// v1\n").unwrap();
        fs::write(app.join("modules/local-mod/android/Mod.kt"), "// kt1\n").unwrap();
        fs::write(
            app.join("modules/local-mod/node_modules/nested/index.js"),
            "module.exports = 1;\n",
        )
        .unwrap();
        fs::write(app.join("plugins/withExt.js"), "module.exports = c => c;\n").unwrap();
        fs::write(app.join("deps/fork.tgz"), b"tar-v1").unwrap();
        fs::write(app.join("src/App.tsx"), "export default () => 1;\n").unwrap();

        let ctx = minimal_ctx(ProjectKind::Expo);
        let base = compute_native_fingerprint(&app, &ctx).unwrap();

        // Android-only, nested node_modules, and JS screen edits must NOT invalidate.
        fs::write(app.join("modules/local-mod/android/Mod.kt"), "// kt2\n").unwrap();
        fs::write(
            app.join("modules/local-mod/node_modules/nested/index.js"),
            "module.exports = 2;\n",
        )
        .unwrap();
        fs::write(app.join("src/App.tsx"), "export default () => 2;\n").unwrap();
        assert_eq!(
            compute_native_fingerprint(&app, &ctx).unwrap().sha256,
            base.sha256
        );

        // Local native module, plugin, local .tgz fork, and pnpm-workspace catalog MUST invalidate.
        fs::write(app.join("modules/local-mod/ios/Mod.swift"), "// v2\n").unwrap();
        let after_mod = compute_native_fingerprint(&app, &ctx).unwrap();
        assert_ne!(after_mod.sha256, base.sha256);

        fs::write(
            app.join("plugins/withExt.js"),
            "module.exports = c => ({ ...c, v: 2 });\n",
        )
        .unwrap();
        let after_plugin = compute_native_fingerprint(&app, &ctx).unwrap();
        assert_ne!(after_plugin.sha256, after_mod.sha256);

        fs::write(app.join("deps/fork.tgz"), b"tar-v2").unwrap();
        let after_deps = compute_native_fingerprint(&app, &ctx).unwrap();
        assert_ne!(after_deps.sha256, after_plugin.sha256);

        fs::write(
            root.path().join("pnpm-workspace.yaml"),
            "catalog:\n  react: 19.3.1\n",
        )
        .unwrap();
        let after_ws = compute_native_fingerprint(&app, &ctx).unwrap();
        assert_ne!(after_ws.sha256, after_deps.sha256);

        fs::write(
            app.join("react-native.config.js"),
            "module.exports = { dependencies: {} };\n",
        )
        .unwrap();
        let after_rn_cfg = compute_native_fingerprint(&app, &ctx).unwrap();
        assert_ne!(after_rn_cfg.sha256, after_ws.sha256);
    }

    #[test]
    fn nitro_ui_fingerprint_hashes_capitalized_modules_dir_and_skips_android() {
        let dir = TempDir::new().unwrap();
        let md = dir.path().join("Modules/T3Markdown");
        fs::create_dir_all(md.join("android")).unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"nitro","dependencies":{"nitro-ui-cli":"0.4.0"}}"#,
        )
        .unwrap();
        fs::write(md.join("Package.swift"), "// swift-tools-version: 6.0\n").unwrap();
        fs::write(md.join("android/Stub.kt"), "// kt1\n").unwrap();

        let ctx = minimal_ctx(ProjectKind::NitroUi);
        let fp1 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        fs::write(md.join("android/Stub.kt"), "// kt2\n").unwrap();
        assert_eq!(
            compute_native_fingerprint(dir.path(), &ctx).unwrap().sha256,
            fp1.sha256
        );

        fs::write(md.join("Package.swift"), "// swift-tools-version: 6.1\n").unwrap();
        let fp2 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_ne!(fp2.sha256, fp1.sha256);
    }

    #[test]
    fn xcode_project_fingerprint_hashes_tuist_and_xcodegen_manifests() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("Tuist")).unwrap();
        fs::write(dir.path().join("Project.swift"), "// v1\n").unwrap();
        fs::write(dir.path().join("Tuist/Package.swift"), "// pkg v1\n").unwrap();
        fs::write(dir.path().join("project-ios.yml"), "name: AppV1\n").unwrap();

        let ctx = minimal_ctx(ProjectKind::XcodeProject);
        let fp1 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert!(fp1.files_hashed >= 3);

        fs::write(dir.path().join("project-ios.yml"), "name: AppV2\n").unwrap();
        let fp2 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_ne!(fp2.sha256, fp1.sha256);

        fs::write(dir.path().join("Tuist/Package.swift"), "// pkg v2\n").unwrap();
        let fp3 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_ne!(fp3.sha256, fp2.sha256);
    }

    #[test]
    fn fingerprint_covers_dotnet_subdirs_props_and_rust_workspace_examples() {
        let dir = TempDir::new().unwrap();

        // DotnetIos with parent Directory.Build.props and depth-2 csproj.
        let dn_root = dir.path().join("dn_ws");
        let dn_sub = dn_root.join("samples/ControlCatalog.iOS");
        fs::create_dir_all(&dn_sub).unwrap();
        fs::write(dn_root.join("Directory.Build.props"), "<Project />\n").unwrap();
        fs::write(
            dn_sub.join("ControlCatalog.iOS.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\" />\n",
        )
        .unwrap();
        let dn_ctx = minimal_ctx(ProjectKind::DotnetIos);
        let dn1 = compute_native_fingerprint(&dn_sub, &dn_ctx).unwrap();
        assert!(dn1.files_hashed >= 2);
        fs::write(
            dn_root.join("Directory.Build.props"),
            "<Project><PropertyGroup/></Project>\n",
        )
        .unwrap();
        let dn2 = compute_native_fingerprint(&dn_sub, &dn_ctx).unwrap();
        assert_ne!(dn1.sha256, dn2.sha256);

        // RustIos Cargo workspace resolving examples/app.
        let rs_ws = dir.path().join("rs_ws");
        fs::create_dir_all(rs_ws.join("examples/app")).unwrap();
        fs::write(
            rs_ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"examples/*\"]\n",
        )
        .unwrap();
        fs::write(
            rs_ws.join("examples/app/Cargo.toml"),
            "[package]\nname = \"ex\"\nversion = \"0.1.0\"\n[target.'cfg(target_os = \"ios\")'.dependencies]\nlibc = \"0.2\"\n",
        )
        .unwrap();
        fs::write(rs_ws.join("examples/app/main.rs"), "fn main() {}\n").unwrap();
        let rs_ctx = minimal_ctx(ProjectKind::RustIos);
        let rs1 = compute_native_fingerprint(&rs_ws, &rs_ctx).unwrap();
        assert!(rs1.files_hashed >= 3);
        fs::write(
            rs_ws.join("examples/app/main.rs"),
            "fn main() { let _ = 1; }\n",
        )
        .unwrap();
        let rs2 = compute_native_fingerprint(&rs_ws, &rs_ctx).unwrap();
        assert_ne!(rs1.sha256, rs2.sha256);
    }

    #[test]
    fn parallel_native_file_hashing_matches_single_file_determinism_above_threshold() {
        let dir = TempDir::new().unwrap();
        let ios_dir = dir.path().join("ios/Sources");
        fs::create_dir_all(&ios_dir).unwrap();
        for idx in 0..32usize {
            fs::write(
                ios_dir.join(format!("File{idx:02}.swift")),
                format!("public let value{idx} = {idx}\n"),
            )
            .unwrap();
        }
        let ctx = minimal_ctx(ProjectKind::Expo);
        let fp1 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        let fp2 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_eq!(fp1.files_hashed, 32);
        assert_eq!(fp1.sha256, fp2.sha256);

        let files =
            collect_native_input_files(dir.path(), ctx.kind, &ctx.extra_native_dirs).unwrap();
        let mut buf = vec![0u8; HASH_BUFFER_BYTES].into_boxed_slice();
        let seq: Vec<_> = files
            .iter()
            .map(|(_, path)| digest_single_file(path, &mut buf).unwrap())
            .collect();
        let par = digest_files_parallel(&files).unwrap();
        assert_eq!(par, seq);

        fs::write(ios_dir.join("File19.swift"), "public let value19 = 999\n").unwrap();
        let fp3 = compute_native_fingerprint(dir.path(), &ctx).unwrap();
        assert_ne!(fp3.sha256, fp1.sha256);
    }
}
