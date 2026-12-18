//! Current-project Native Fingerprint inspection and retention.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{CachedBuildEntry, NativeBuildCache, fingerprint_app_dir};

use crate::build_common::{is_safe_internal_symlink, resolve_build_root, validate_app_name};
use crate::cache::{BUILD_LOCK_FILENAME, DIR_WALK_DEPTH_MAX, acquire_lock_nonblocking};
use crate::release::RemoteCacheStatusReport;
use crate::toolchain::EnvSnapshot;

const INDEX: &str = "fingerprint-cache.json";
const SCAN_ENTRIES_MAX: u32 = 500_000;

#[derive(Debug, serde::Serialize)]
struct Entry {
    fingerprint: String,
    path: PathBuf,
    bytes: u64,
    exists: bool,
    selected: bool,
    #[serde(skip)]
    root: PathBuf,
    #[serde(skip)]
    modified: Option<SystemTime>,
}

/// Native cache inventory alongside the existing remote status fields.
#[derive(Debug, serde::Serialize)]
pub struct CacheStatusReport {
    /// Current project's indexed apps.
    pub native: NativeCacheReport,
    /// Remote binary cache configuration and local hit information.
    #[serde(flatten)]
    pub remote: RemoteCacheStatusReport,
}

/// Snapshot before pruning. Selected entries include stale records for missing bundles.
#[derive(Debug, Default, serde::Serialize)]
pub struct NativeCacheReport {
    /// Indexed entries across this project's build roots.
    pub entry_count: u64,
    /// Total logical size of indexed app files.
    pub total_bytes: u64,
    /// Bytes selected for pruning.
    pub selected_bytes: u64,
    /// Bytes removed during a successful prune.
    pub reclaimed_bytes: u64,
    /// Whether pruning was simulated.
    pub dry_run: bool,
    entries: Vec<Entry>,
}

impl NativeCacheReport {
    /// Print newest first, including each proposed or completed removal.
    ///
    /// # Errors
    /// Returns the output error if writing fails.
    pub fn write_human(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        writeln!(
            out,
            "Native cache: {} entries, {} bytes",
            self.entry_count, self.total_bytes
        )?;
        for entry in &self.entries {
            let action = match (entry.selected, self.dry_run, entry.exists) {
                (true, true, _) => "would prune",
                (true, false, _) => "pruned",
                (_, _, false) => "missing",
                _ => "cached",
            };
            writeln!(
                out,
                "{action} {} ({} bytes)",
                entry.path.display(),
                entry.bytes
            )?;
        }
        Ok(())
    }
}

struct Index {
    _guard: Option<File>,
    cache: NativeBuildCache,
    changed: bool,
}

/// Inspect both the current build root and local fallback, retaining the newest
/// `keep` extant apps across both when pruning. A missing count means status only.
///
/// # Errors
/// Rejects redirected paths, malformed records, contention and incomplete traversal
/// before removing any bundle. Never creates a directory to inspect it.
pub fn native_cache(
    project: &Path,
    env: &EnvSnapshot,
    keep: Option<u32>,
    dry_run: bool,
) -> Result<NativeCacheReport, XdevError> {
    let roots = BTreeSet::from([
        resolve_build_root(project, env),
        project.join(".xdev/build"),
    ]);
    let mut indexes = BTreeMap::new();
    let mut report = NativeCacheReport {
        dry_run,
        ..NativeCacheReport::default()
    };
    let write = keep.is_some() && !dry_run;
    let mut budget = SCAN_ENTRIES_MAX;
    let mut seen = BTreeSet::new();
    for path in roots {
        let root = std::path::absolute(&path).map_err(|e| XdevError::io(&path, &e))?;
        if indexes.contains_key(&root) {
            continue;
        }
        let Some(index) = open_index(&root, write)? else {
            continue;
        };
        for (fp, record) in &index.cache.entries {
            let entry = inspect_entry(&root, fp, record, &mut budget)?;
            if !seen.insert(entry.path.clone()) {
                return Err(unsafe_path(&entry.path));
            }
            report.total_bytes = report.total_bytes.saturating_add(entry.bytes);
            report.entries.push(entry);
        }
        indexes.insert(root, index);
    }
    report.entry_count = report.entries.len() as u64;
    report.entries.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    if let Some(keep) = keep {
        // Missing bundles sort last and never consume a retention slot.
        for (rank, entry) in report.entries.iter_mut().enumerate() {
            entry.selected = !entry.exists || rank >= keep as usize;
            if entry.selected {
                report.selected_bytes = report.selected_bytes.saturating_add(entry.bytes);
            }
        }
    }
    if write {
        prune(&report.entries, &mut indexes)?;
        report.reclaimed_bytes = report.selected_bytes;
    }
    Ok(report)
}

fn unsafe_path(path: &Path) -> XdevError {
    XdevError::new(
        ErrorCode::InvalidManifest,
        format!("unsafe native cache path: {}", path.display()),
    )
}

// Inspect each ancestor even when the final entry is missing or a dangling link.
fn checked_directory(path: &Path) -> Result<bool, XdevError> {
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        if part == Component::ParentDir || part.as_os_str() == "node_modules" {
            return Err(unsafe_path(path));
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(unsafe_path(&current)),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(XdevError::io(&current, &e)),
        }
    }
    if fs::canonicalize(path).map_err(|e| XdevError::io(path, &e))? != path {
        return Err(unsafe_path(path));
    }
    Ok(true)
}

fn regular_file(path: &Path) -> Result<bool, XdevError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(unsafe_path(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(XdevError::io(path, &e)),
    }
}

fn open_index(root: &Path, write: bool) -> Result<Option<Index>, XdevError> {
    let path = root.join(INDEX);
    if root.parent().is_none() || !checked_directory(root)? || !regular_file(&path)? {
        return Ok(None);
    }
    let lock = root.join(BUILD_LOCK_FILENAME);
    let guard = if regular_file(&lock)? || write {
        Some(acquire_lock_nonblocking(&lock)?.map_err(|_| {
            XdevError::new(
                ErrorCode::IoError,
                format!("native build cache is locked: {}", root.display()),
            )
        })?)
    } else {
        None
    };
    let cache = NativeBuildCache::load_or_empty(&path)?;
    Ok(Some(Index {
        _guard: guard,
        cache,
        changed: false,
    }))
}

fn inspect_entry(
    root: &Path,
    fp: &str,
    record: &CachedBuildEntry,
    budget: &mut u32,
) -> Result<Entry, XdevError> {
    if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) || fp != record.fingerprint {
        return Err(unsafe_path(&root.join(INDEX)));
    }
    validate_app_name(&record.app_name)?;
    let path = fingerprint_app_dir(root, fp).join(format!("{}.app", record.app_name));
    if path != record.app_bundle_path {
        return Err(unsafe_path(&root.join(INDEX)));
    }
    let exists = checked_directory(&path)?;
    let (bytes, modified) = if exists {
        let modified = fs::metadata(&path)
            .and_then(|m| m.modified())
            .map_err(|e| XdevError::io(&path, &e))?;
        (bundle_size(&path, budget)?, Some(modified))
    } else {
        (0, None)
    };
    Ok(Entry {
        fingerprint: fp.to_owned(),
        path,
        bytes,
        exists,
        selected: false,
        root: root.to_owned(),
        modified,
    })
}

fn bundle_size(app: &Path, budget: &mut u32) -> Result<u64, XdevError> {
    let mut stack = vec![(app.to_path_buf(), 0usize)];
    let mut total = 0u64;
    while let Some((dir, depth)) = stack.pop() {
        if depth > DIR_WALK_DEPTH_MAX {
            return Err(unsafe_path(&dir));
        }
        for item in fs::read_dir(&dir).map_err(|e| XdevError::io(&dir, &e))? {
            *budget = budget.checked_sub(1).ok_or_else(|| {
                XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    "too many files in native cache",
                )
            })?;
            let path = item.map_err(|e| XdevError::io(&dir, &e))?.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| XdevError::io(&path, &e))?;
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() && !path.ends_with("node_modules") {
                stack.push((path, depth.saturating_add(1)));
            } else if meta.file_type().is_symlink() && is_safe_internal_symlink(app, &path)? {
                // Keep internal framework links accounted for without following targets outside app.
            } else {
                return Err(unsafe_path(&path));
            }
        }
    }
    Ok(total)
}

fn prune(entries: &[Entry], indexes: &mut BTreeMap<PathBuf, Index>) -> Result<(), XdevError> {
    for entry in entries.iter().filter(|entry| entry.selected) {
        let index = indexes
            .get_mut(&entry.root)
            .ok_or_else(|| unsafe_path(&entry.root))?;
        if entry.exists && checked_directory(&entry.path)? {
            fs::remove_dir_all(&entry.path).map_err(|e| XdevError::io(&entry.path, &e))?;
            let parent = fingerprint_app_dir(&entry.root, &entry.fingerprint);
            if let Err(e) = fs::remove_dir(&parent)
                && !matches!(e.kind(), ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound)
            {
                return Err(XdevError::io(&parent, &e));
            }
        }
        index.cache.entries.remove(&entry.fingerprint);
        index.changed = true;
    }
    for (root, index) in indexes {
        if index.changed {
            index.cache.save_atomic(&root.join(INDEX))?;
        }
    }
    Ok(())
}
