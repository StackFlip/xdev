//! Fingerprinted codegen and autolinking skip cache for Expo and bare React Native builds.
//!
//! Computes a deterministic input stamp over workspace manifests, lockfiles, `node_modules`
//! install state, local native module specs, and autolinking exclusions so unchanged builds
//! skip re-invoking Node autolinking and React Native Codegen while always regenerating when any
//! input or `--no-build-cache` requires it.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};
use xdev_core::autolinking::{ExpoAutolinkingManifest, RnAutolinkingManifest};
use xdev_core::error::XdevError;
use xdev_core::overlay::SafeOutputRoot;

use crate::release::write_atomic_bytes;

const CODEGEN_STAMP_SCHEMA: &str = "xdev-codegen-stamp-v1";
const CODEGEN_STAMP_FILE: &str = "codegen-stamp.json";
const MAX_STAMP_JSON_BYTES: u64 = 8 * 1024 * 1024;
const MAX_HASHED_FILE_BYTES: u64 = 16 * 1024 * 1024;
const WORKSPACE_DEPTH_MAX: usize = 6;
const SPEC_WALK_DEPTH_MAX: usize = 8;
const MAX_WALK_FILES: usize = 16_384;

const ROOT_MANIFESTS: [&str; 19] = [
    "package.json",
    "app.json",
    "app.config.js",
    "app.config.ts",
    "app.config.mjs",
    "app.config.cjs",
    "react-native.config.js",
    "react-native.config.cjs",
    "react-native.config.mjs",
    "react-native.config.ts",
    "package-lock.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "ios/Podfile",
    "ios/Podfile.lock",
    "ios/Podfile.properties.json",
];

const NODE_MODULES_MARKERS: [&str; 5] = [
    ".modules.yaml",
    ".pnpm/lock.yaml",
    ".package-lock.json",
    ".yarn-state.yml",
    ".bun",
];

const SCAN_ROOTS: [&str; 7] = [
    "modules", "packages", "plugins", "deps", "specs", "src", "app",
];

const SKIP_DIRS: [&str; 7] = [
    "node_modules",
    ".git",
    ".xdev",
    "build",
    ".build",
    "android",
    "Pods",
];

/// Pipeline flavor owning a codegen stamp entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CodegenTargetKind {
    /// Managed/prebuild Expo pipeline (`expo-modules-autolinking` + RN codegen + provider Swift).
    Expo,
    /// Bare React Native pipeline (`react-native config` + RN codegen).
    BareReactNative,
}

/// Persisted codegen cache record written atomically inside `<build_root>/codegen-stamp.json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodegenCacheRecord {
    /// Schema marker matching `CODEGEN_STAMP_SCHEMA`.
    pub schema: String,
    /// Project kind owning this stamp.
    pub kind: CodegenTargetKind,
    /// Deterministic SHA-256 hex digest across all codegen/autolinking inputs.
    pub stamp_sha256: String,
    /// Cached `RnAutolinkingManifest` matching `<codegen_dir>/build/generated/autolinking/autolinking.json`.
    pub rn_manifest: RnAutolinkingManifest,
    /// Cached `ExpoAutolinkingManifest` for Expo builds (`None` for bare React Native).
    pub expo_manifest: Option<ExpoAutolinkingManifest>,
    /// Cached JS entry path resolved from `package.json` (`None` when absent or bare RN).
    pub js_entry_path: Option<PathBuf>,
}

impl CodegenCacheRecord {
    /// Constructs a stamped [`CodegenCacheRecord`] tagged with the active schema version.
    #[must_use]
    pub fn new(
        kind: CodegenTargetKind,
        stamp_sha256: String,
        rn_manifest: RnAutolinkingManifest,
        expo_manifest: Option<ExpoAutolinkingManifest>,
        js_entry_path: Option<PathBuf>,
    ) -> Self {
        Self {
            schema: CODEGEN_STAMP_SCHEMA.to_owned(),
            kind,
            stamp_sha256,
            rn_manifest,
            expo_manifest,
            js_entry_path,
        }
    }
}

/// Inputs used to compute a deterministic codegen cache key.
#[derive(Debug)]
pub struct CodegenStampInput<'a> {
    /// Project root directory (`options.project_dir`).
    pub project_dir: &'a Path,
    /// Pipeline kind (`Expo` or `BareReactNative`).
    pub kind: CodegenTargetKind,
    /// Resolved `react-native` package directory.
    pub rn_root: &'a Path,
    /// Resolved `expo` package directory (`None` for bare React Native).
    pub expo_root: Option<&'a Path>,
    /// Excluded Expo autolinking modules (`--exclude` arguments).
    pub excludes: &'a [String],
}

/// Computes a deterministic SHA-256 digest covering all inputs affecting autolinking & RN codegen.
#[must_use]
pub fn compute_codegen_input_stamp(input: &CodegenStampInput<'_>) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, "schema", CODEGEN_STAMP_SCHEMA);
    let kind_tag = match input.kind {
        CodegenTargetKind::Expo => "expo",
        CodegenTargetKind::BareReactNative => "bare-rn",
    };
    hash_str(&mut hasher, "kind", kind_tag);
    hash_str(
        &mut hasher,
        "project_dir",
        &input.project_dir.to_string_lossy(),
    );
    hash_str(&mut hasher, "rn_root", &input.rn_root.to_string_lossy());
    if let Some(expo) = input.expo_root {
        hash_str(&mut hasher, "expo_root", &expo.to_string_lossy());
    }
    let mut sorted_ex: Vec<&str> = input.excludes.iter().map(String::as_str).collect();
    sorted_ex.sort_unstable();
    for ex in sorted_ex {
        hash_str(&mut hasher, "exclude", ex);
    }
    hash_workspace_manifests_and_node_modules(&mut hasher, input.project_dir);
    hash_local_spec_and_module_trees(&mut hasher, input.project_dir);
    hex_lower(&hasher.finalize())
}

/// Attempts to reuse a previously stamped `<build_root>/codegen/` output directory.
#[must_use]
pub fn try_load_valid_codegen_cache(
    build_root: &SafeOutputRoot,
    codegen_dir: &Path,
    expected_kind: CodegenTargetKind,
    expected_stamp: &str,
) -> Option<CodegenCacheRecord> {
    let stamp_path = build_root.path().join(CODEGEN_STAMP_FILE);
    let bytes = read_bounded_regular(&stamp_path, MAX_STAMP_JSON_BYTES)?;
    let record: CodegenCacheRecord = serde_json::from_slice(&bytes).ok()?;
    if record.schema != CODEGEN_STAMP_SCHEMA
        || record.kind != expected_kind
        || record.stamp_sha256 != expected_stamp
    {
        return None;
    }
    if !verify_codegen_outputs(codegen_dir, &record) {
        return None;
    }
    Some(record)
}

/// Invalidate the previous record before touching outputs. A failed generation can
/// leave a partial tree that must never satisfy the previous input stamp.
pub(crate) fn reset_codegen(build_root: &SafeOutputRoot) -> Result<(), XdevError> {
    let stamp = build_root.assert_contained(Path::new(CODEGEN_STAMP_FILE))?;
    match fs::remove_file(&stamp) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(XdevError::io(&stamp, &err));
        }
        _ => {}
    }
    crate::build_common::reset_generated(build_root, "codegen")
}

/// Persists `<build_root>/codegen-stamp.json` atomically after codegen succeeds.
///
/// # Errors
///
/// Returns [`XdevError`] if serializing or atomically writing the stamp file fails.
pub fn store_codegen_cache(
    build_root: &SafeOutputRoot,
    record: &CodegenCacheRecord,
) -> Result<(), XdevError> {
    let bytes = serde_json::to_vec(record).map_err(|err| {
        XdevError::io(
            &build_root.path().join(CODEGEN_STAMP_FILE),
            &std::io::Error::other(err),
        )
    })?;
    write_atomic_bytes(&build_root.path().join(CODEGEN_STAMP_FILE), &bytes)
}

/// Verifies that expected generated codegen outputs exist cleanly on disk without symlinks.
#[must_use]
fn verify_codegen_outputs(codegen_dir: &Path, record: &CodegenCacheRecord) -> bool {
    let Ok(dir_meta) = fs::symlink_metadata(codegen_dir) else {
        return false;
    };
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return false;
    }
    if !is_regular_file(&codegen_dir.join("build/generated/autolinking/autolinking.json")) {
        return false;
    }
    if record.kind == CodegenTargetKind::Expo
        && !is_regular_file(&codegen_dir.join("ExpoModulesProvider.swift"))
    {
        return false;
    }
    if let Some(entry) = &record.js_entry_path
        && !entry.is_file()
    {
        return false;
    }
    let deps_dir = codegen_dir.join("build/generated/ios");
    let has_generated_dir = deps_dir.is_dir() && !deps_dir.is_symlink();
    has_generated_dir || record.rn_manifest.dependencies.is_empty()
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
}

fn hash_workspace_manifests_and_node_modules(hasher: &mut Sha256, project_dir: &Path) {
    let mut cursor = Some(project_dir);
    for depth in 0..=WORKSPACE_DEPTH_MAX {
        let Some(dir) = cursor else {
            break;
        };
        for rel in ROOT_MANIFESTS {
            let candidate = dir.join(rel);
            if candidate.is_file() {
                hash_file_contents_or_stat(hasher, &format!("ws-{depth}/{rel}"), &candidate);
            }
        }
        let nm = dir.join("node_modules");
        if nm.is_dir() {
            hash_node_modules_state(hasher, depth, &nm);
        }
        cursor = dir.parent();
    }
}

fn hash_node_modules_state(hasher: &mut Sha256, depth: usize, nm_dir: &Path) {
    hash_path_stat(hasher, &format!("nm-{depth}"), nm_dir);
    for marker in NODE_MODULES_MARKERS {
        let path = nm_dir.join(marker);
        if path.exists() {
            hash_file_contents_or_stat(hasher, &format!("nm-{depth}/{marker}"), &path);
        }
    }
    let mut entry_names = Vec::new();
    if let Ok(entries) = fs::read_dir(nm_dir) {
        for entry in entries.take(2_048).flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if name.starts_with('@') {
                collect_scoped_package_metas(hasher, depth, &name, &entry.path(), &mut entry_names);
            } else {
                hash_package_meta_dir(hasher, &format!("nm-{depth}/{name}"), &entry.path());
                entry_names.push(name);
            }
        }
    }
    entry_names.sort();
    for name in entry_names {
        hash_str(hasher, "nm-entry", &name);
    }
}

fn collect_scoped_package_metas(
    hasher: &mut Sha256,
    depth: usize,
    scope: &str,
    scope_dir: &Path,
    out: &mut Vec<String>,
) {
    let Ok(entries) = fs::read_dir(scope_dir) else {
        return;
    };
    for entry in entries.take(1_024).flatten() {
        let pkg = entry.file_name().to_string_lossy().into_owned();
        let full_name = format!("{scope}/{pkg}");
        hash_package_meta_dir(hasher, &format!("nm-{depth}/{full_name}"), &entry.path());
        out.push(full_name);
    }
}

fn hash_package_meta_dir(hasher: &mut Sha256, prefix: &str, pkg_dir: &Path) {
    for rel in [
        "package.json",
        "expo-module.config.json",
        "react-native.config.js",
        "react-native.config.cjs",
    ] {
        let path = pkg_dir.join(rel);
        if path.is_file() {
            hash_path_stat(hasher, &format!("{prefix}/{rel}"), &path);
        }
    }
}

fn hash_local_spec_and_module_trees(hasher: &mut Sha256, project_dir: &Path) {
    let mut visited = Vec::new();
    let mut seen_dirs = BTreeSet::new();
    for sub in SCAN_ROOTS {
        let root = project_dir.join(sub);
        if root.is_dir() && seen_dirs.insert(root.clone()) {
            walk_spec_tree(project_dir, &root, sub, 0, &mut visited);
        }
    }
    visited.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel_key, path, hash_bytes) in visited {
        if hash_bytes {
            hash_file_contents_or_stat(hasher, &rel_key, &path);
        } else {
            hash_path_stat(hasher, &rel_key, &path);
        }
    }
}

fn walk_spec_tree(
    project_dir: &Path,
    dir: &Path,
    root_name: &str,
    depth: usize,
    out: &mut Vec<(String, PathBuf, bool)>,
) {
    if depth > SPEC_WALK_DEPTH_MAX || out.len() >= MAX_WALK_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        if out.len() >= MAX_WALK_FILES {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if path.is_dir() {
            if !SKIP_DIRS.contains(&name_str.as_ref()) {
                walk_spec_tree(project_dir, &path, root_name, depth + 1, out);
            }
            continue;
        }
        if let Some(hash_bytes) = classify_codegen_local_file(root_name, &name_str) {
            let rel = path
                .strip_prefix(project_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path, hash_bytes));
        }
    }
}

fn classify_codegen_local_file(root_name: &str, file_name: &str) -> Option<bool> {
    if matches!(
        file_name,
        "package.json"
            | "expo-module.config.json"
            | "react-native.config.js"
            | "react-native.config.cjs"
            | "react-native.config.mjs"
            | "react-native.config.ts"
            | "app.plugin.js"
            | "app.plugin.ts"
    ) {
        return Some(true);
    }
    let is_code = Path::new(file_name).extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("ts")
            || ext.eq_ignore_ascii_case("tsx")
            || ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("jsx")
    });
    if !is_code {
        return None;
    }
    let is_spec_name = file_name.starts_with("Native")
        || file_name.contains("NativeComponent.")
        || matches!(
            root_name,
            "modules" | "packages" | "plugins" | "deps" | "specs"
        );
    is_spec_name.then_some(true)
}

fn hash_file_contents_or_stat(hasher: &mut Sha256, label: &str, path: &Path) {
    hash_str(hasher, "content", label);
    if let Some(bytes) = read_bounded_regular(path, MAX_HASHED_FILE_BYTES) {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        hasher.update(len.to_le_bytes());
        hasher.update(&bytes);
        return;
    }
    hash_path_stat(hasher, label, path);
}

fn hash_path_stat(hasher: &mut Sha256, label: &str, path: &Path) {
    hash_str(hasher, "stat", label);
    let Ok(meta) = fs::symlink_metadata(path) else {
        hash_str(hasher, "missing", label);
        return;
    };
    hasher.update(meta.len().to_le_bytes());
    if let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
    {
        hasher.update(dur.as_secs().to_le_bytes());
        hasher.update(dur.subsec_nanos().to_le_bytes());
    }
}

fn hash_str(hasher: &mut Sha256, tag: &str, value: &str) {
    hasher.update(tag.as_bytes());
    hasher.update([0u8]);
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update([0xffu8]);
}

fn read_bounded_regular(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > max_bytes {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (u64::try_from(bytes.len()).ok()? <= max_bytes).then_some(bytes)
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

    fn seed_codegen_dir(codegen_dir: &Path, is_expo: bool) {
        fs::create_dir_all(codegen_dir.join("build/generated/autolinking")).unwrap();
        fs::create_dir_all(codegen_dir.join("build/generated/ios")).unwrap();
        fs::write(
            codegen_dir.join("build/generated/autolinking/autolinking.json"),
            r#"{"dependencies":{}}"#,
        )
        .unwrap();
        if is_expo {
            fs::write(
                codegen_dir.join("ExpoModulesProvider.swift"),
                "// provider\n",
            )
            .unwrap();
        }
    }

    #[test]
    fn partial_regeneration_cannot_reuse_a_previous_stamp() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let output = root.path().join("codegen");
        let kind = CodegenTargetKind::BareReactNative;
        let record = CodegenCacheRecord::new(
            kind,
            "old".to_owned(),
            RnAutolinkingManifest::default(),
            None,
            None,
        );
        seed_codegen_dir(&output, false);
        store_codegen_cache(&root, &record).unwrap();
        assert!(try_load_valid_codegen_cache(&root, &output, kind, "old").is_some());
        reset_codegen(&root).unwrap();
        assert!(!output.exists());
        seed_codegen_dir(&output, false);
        assert!(try_load_valid_codegen_cache(&root, &output, kind, "old").is_none());
    }

    fn seed_stamp_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let proj = root.join("app");
        let rn_root = proj.join("node_modules/react-native");
        let expo_root = proj.join("node_modules/expo");
        fs::create_dir_all(proj.join("src/screens")).unwrap();
        fs::create_dir_all(proj.join("src/specs")).unwrap();
        fs::create_dir_all(&rn_root).unwrap();
        fs::create_dir_all(&expo_root).unwrap();
        fs::write(
            proj.join("package.json"),
            r#"{"name":"demo","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(proj.join("src/screens/Home.tsx"), "export const x = 1;\n").unwrap();
        fs::write(
            proj.join("src/specs/NativeFoo.ts"),
            "export interface Spec {}\n",
        )
        .unwrap();
        (proj, rn_root, expo_root)
    }

    #[test]
    fn codegen_stamp_hits_unchanged_inputs_and_invalidates_on_manifest_or_spec_change() {
        let dir = TempDir::new().unwrap();
        let (proj, rn_root, expo_root) = seed_stamp_fixture(dir.path());
        let excludes = vec!["expo-dev-launcher".to_owned()];
        let input = CodegenStampInput {
            project_dir: &proj,
            kind: CodegenTargetKind::Expo,
            rn_root: &rn_root,
            expo_root: Some(&expo_root),
            excludes: &excludes,
        };
        let stamp1 = compute_codegen_input_stamp(&input);

        let build_root = SafeOutputRoot::open_or_create(&proj.join(".xdev/build")).unwrap();
        let codegen_dir = build_root.path().join("codegen");
        seed_codegen_dir(&codegen_dir, true);
        let record = CodegenCacheRecord::new(
            CodegenTargetKind::Expo,
            stamp1.clone(),
            RnAutolinkingManifest::default(),
            Some(ExpoAutolinkingManifest::default()),
            None,
        );
        store_codegen_cache(&build_root, &record).unwrap();

        fs::write(proj.join("src/screens/Home.tsx"), "export const x = 2;\n").unwrap();
        let stamp_screen = compute_codegen_input_stamp(&input);
        assert_eq!(stamp_screen, stamp1);
        assert!(
            try_load_valid_codegen_cache(
                &build_root,
                &codegen_dir,
                CodegenTargetKind::Expo,
                &stamp_screen
            )
            .is_some()
        );

        fs::write(
            proj.join("src/specs/NativeFoo.ts"),
            "export interface Spec { ping(): void }\n",
        )
        .unwrap();
        let stamp_spec = compute_codegen_input_stamp(&input);
        assert_ne!(stamp_spec, stamp1);
        assert!(
            try_load_valid_codegen_cache(
                &build_root,
                &codegen_dir,
                CodegenTargetKind::Expo,
                &stamp_spec
            )
            .is_none()
        );

        fs::remove_file(codegen_dir.join("ExpoModulesProvider.swift")).unwrap();
        assert!(
            try_load_valid_codegen_cache(
                &build_root,
                &codegen_dir,
                CodegenTargetKind::Expo,
                &stamp1
            )
            .is_none()
        );
    }
}
