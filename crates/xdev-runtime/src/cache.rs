//! Local disk-usage inspection (`xdev cache du`) and lock-safe cleanup (`xdev cache clean`).
//!
//! Tracks `xdev`'s isolated per-project build caches, shared XCFramework/Maven extraction
//! caches, remote binary cache staging, and read-only `xtoolbox` toolchain cache sizes while
//! respecting active `native-build.lock` and `<stem>.lock` advisory file locks.

pub use crate::native_cache::{CacheStatusReport, NativeCacheReport, native_cache};

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

use xdev_core::error::{ErrorCode, XdevError};

use crate::build_common::{
    project_cache_key, read_lock_holder_pid, resolve_build_root, resolve_cache_base,
    resolve_shared_cache_dir,
};
use crate::toolchain::EnvSnapshot;

pub(crate) const DIR_WALK_DEPTH_MAX: usize = 64;
pub(crate) const BUILD_LOCK_FILENAME: &str = "native-build.lock";

/// Disk-usage summary for one cache directory or bucket.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CacheEntryUsage {
    /// Display category or project cache identifier.
    pub name: String,
    /// Filesystem path inspected.
    pub path: PathBuf,
    /// Cumulative regular-file byte size (symlinks are never followed).
    pub bytes: u64,
    /// Human-readable IEC size string (for example `128.4 MiB` or `0 B`).
    pub human_size: String,
    /// Number of regular files counted.
    pub files: u64,
    /// Whether `path` currently exists on disk.
    pub exists: bool,
    /// Whether an active advisory lock currently protects `path`.
    pub locked: bool,
    /// Holder PID recorded in lock metadata when `locked == true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_holder_pid: Option<String>,
}

/// Complete disk-usage breakdown returned by [`inspect_cache_du`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CacheDuReport {
    /// Per-project native build caches (`<cache_base>/projects/*/build` or fallback `.xdev/build`).
    pub project_builds: Vec<CacheEntryUsage>,
    /// Shared extracted XCFrameworks (`<cache_base>/frameworks`).
    pub shared_xcframeworks: CacheEntryUsage,
    /// Shared downloaded archives and staging files at the root of `<cache_base>`.
    pub shared_downloads: CacheEntryUsage,
    /// Shared remote binary cache local directory (`remote-binary-cache`).
    pub remote_binary_cache: CacheEntryUsage,
    /// Read-only `xtoolbox`-managed toolchain and cache directories (never removed by `clean`).
    pub toolchain_caches: Vec<CacheEntryUsage>,
    /// Total bytes across `xdev`-owned caches (`project_builds` + `shared_*` + `remote_binary_cache`).
    pub xdev_total_bytes: u64,
    /// Human-readable total for `xdev`-owned caches.
    pub xdev_total_human: String,
    /// Total bytes across `xtoolbox`-managed toolchain caches.
    pub toolchain_total_bytes: u64,
    /// Human-readable total for `xtoolbox`-managed toolchain caches.
    pub toolchain_total_human: String,
    /// Combined `xdev` + `xtoolbox` toolchain byte total.
    pub combined_total_bytes: u64,
    /// Human-readable combined total.
    pub combined_total_human: String,
}

/// One locked cache bucket left untouched by [`clean_caches`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CacheCleanSkip {
    /// Protected path left untouched.
    pub path: PathBuf,
    /// Holder PID read from lock metadata when available.
    pub holder_pid: String,
    /// Human-readable skip reason.
    pub reason: String,
}

/// One cache bucket removed by [`clean_caches`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CacheCleanRemoved {
    /// Display bucket label.
    pub name: String,
    /// Removed directory or root path.
    pub path: PathBuf,
    /// Reclaimed regular-file byte count.
    pub reclaimed_bytes: u64,
    /// Human-readable reclaimed byte count.
    pub reclaimed_human: String,
}

/// Summary returned by [`clean_caches`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CacheCleanReport {
    /// Cleanup scope (`"project"` or `"all"`).
    pub mode: String,
    /// Cleaned cache entries.
    pub removed: Vec<CacheCleanRemoved>,
    /// Active locked entries safely skipped without deletion.
    pub skipped_locked: Vec<CacheCleanSkip>,
    /// Total bytes reclaimed.
    pub reclaimed_bytes: u64,
    /// Human-readable total bytes reclaimed.
    pub reclaimed_human: String,
}

/// Formats `bytes` into an IEC size string (`B`, `KiB`, `MiB`, `GiB`) without floating-point casts.
#[must_use]
pub fn format_human_bytes(bytes: u64) -> String {
    const KIB: u128 = 1024;
    const MIB: u128 = 1024 * KIB;
    const GIB: u128 = 1024 * MIB;
    let b = u128::from(bytes);
    if b >= GIB {
        let tenths = (b.saturating_mul(10) + GIB / 2) / GIB;
        format!("{}.{} GiB", tenths / 10, tenths % 10)
    } else if b >= MIB {
        let tenths = (b.saturating_mul(10) + MIB / 2) / MIB;
        format!("{}.{} MiB", tenths / 10, tenths % 10)
    } else if b >= KIB {
        let tenths = (b.saturating_mul(10) + KIB / 2) / KIB;
        format!("{}.{} KiB", tenths / 10, tenths % 10)
    } else {
        format!("{bytes} B")
    }
}

/// Computes a human- and JSON-ready breakdown of `xdev` project builds, shared XCFrameworks/Maven
/// downloads, remote binary cache, and read-only `xtoolbox` toolchain caches.
///
/// # Errors
///
/// Returns [`XdevError`] if an unreadable directory prevents inspecting required cache metadata.
pub fn inspect_cache_du(
    cwd: &Path,
    env: &EnvSnapshot,
    project_filter: Option<&Path>,
    cache_dir_override: Option<&Path>,
) -> Result<CacheDuReport, XdevError> {
    let cwd_build_root = resolve_build_root(cwd, env);
    let shared_root = resolve_shared_cache_dir(env, &cwd_build_root);
    let project_builds = collect_project_build_entries(cwd, env, &shared_root, project_filter)?;
    let shared_xcframeworks =
        measure_dir_entry("shared xcframeworks", &shared_root.join("frameworks"))?;
    let shared_downloads = measure_shared_downloads_entry(&shared_root)?;
    let remote_dir = cache_dir_override.map_or_else(
        || shared_root.join("remote-binary-cache"),
        Path::to_path_buf,
    );
    let remote_binary_cache = measure_dir_entry("remote binary cache", &remote_dir)?;
    let toolchain_caches = collect_toolchain_cache_entries(env)?;

    let projects_sum: u64 = project_builds
        .iter()
        .fold(0, |acc, item| acc.saturating_add(item.bytes));
    let xdev_total_bytes = projects_sum
        .saturating_add(shared_xcframeworks.bytes)
        .saturating_add(shared_downloads.bytes)
        .saturating_add(remote_binary_cache.bytes);
    let toolchain_total_bytes: u64 = toolchain_caches
        .iter()
        .fold(0, |acc, item| acc.saturating_add(item.bytes));
    let combined_total_bytes = xdev_total_bytes.saturating_add(toolchain_total_bytes);

    Ok(CacheDuReport {
        project_builds,
        shared_xcframeworks,
        shared_downloads,
        remote_binary_cache,
        toolchain_caches,
        xdev_total_bytes,
        xdev_total_human: format_human_bytes(xdev_total_bytes),
        toolchain_total_bytes,
        toolchain_total_human: format_human_bytes(toolchain_total_bytes),
        combined_total_bytes,
        combined_total_human: format_human_bytes(combined_total_bytes),
    })
}

/// Safely cleans either one project's build cache or all `xdev` project and shared caches while
/// respecting active `native-build.lock` and `<stem>.lock` advisory locks.
///
/// Toolchain caches owned by `xtoolbox` are never deleted.
///
/// # Errors
///
/// Returns [`XdevError`] when filesystem deletion fails for an unlocked path or both
/// `project_dir` and `all` are specified.
pub fn clean_caches(
    cwd: &Path,
    env: &EnvSnapshot,
    project_dir: Option<&Path>,
    all: bool,
    cache_dir_override: Option<&Path>,
) -> Result<CacheCleanReport, XdevError> {
    if project_dir.is_some() && all {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "`--project` and `--all` are mutually exclusive for `xdev cache clean`",
        ));
    }
    if all {
        return clean_all_caches(cwd, env, cache_dir_override);
    }
    let target_project = project_dir.unwrap_or(cwd);
    let build_root = resolve_build_root(target_project, env);
    let label = format!("project:{}", project_cache_key(target_project));
    let mut removed = Vec::new();
    let mut skipped_locked = Vec::new();
    clean_build_dir_respecting_lock(&label, &build_root, &mut removed, &mut skipped_locked)?;
    let reclaimed_bytes = removed
        .iter()
        .fold(0_u64, |acc, r| acc.saturating_add(r.reclaimed_bytes));
    Ok(CacheCleanReport {
        mode: "project".to_owned(),
        removed,
        skipped_locked,
        reclaimed_bytes,
        reclaimed_human: format_human_bytes(reclaimed_bytes),
    })
}

/// Renders a human-readable [`CacheDuReport`] summary table to `stdout`.
///
/// # Errors
///
/// Returns [`std::io::Error`] if writing to `stdout` fails.
pub fn write_human_cache_du(report: &CacheDuReport, stdout: &mut dyn Write) -> std::io::Result<()> {
    writeln!(stdout, "xdev cache disk usage:")?;
    if report.project_builds.is_empty() {
        writeln!(stdout, "  project builds: none")?;
    } else {
        for item in &report.project_builds {
            let name = &item.name;
            let human_size = &item.human_size;
            let files = item.files;
            let path_disp = item.path.display();
            let lock_note = item
                .lock_holder_pid
                .as_ref()
                .map_or_else(String::new, |pid| format!(" [LOCKED pid={pid}]"));
            writeln!(
                stdout,
                "  project build ({name}): {human_size:>10} ({files} files){lock_note} -> {path_disp}"
            )?;
        }
    }
    for bucket in [
        &report.shared_xcframeworks,
        &report.shared_downloads,
        &report.remote_binary_cache,
    ] {
        let label = format!("{}:", bucket.name);
        let human_size = &bucket.human_size;
        let files = bucket.files;
        let path_disp = bucket.path.display();
        let lock_note = bucket
            .lock_holder_pid
            .as_ref()
            .map_or_else(String::new, |pid| format!(" [LOCKED pid={pid}]"));
        writeln!(
            stdout,
            "  {label:<24} {human_size:>10} ({files} files){lock_note} -> {path_disp}"
        )?;
    }
    for tc in &report.toolchain_caches {
        let label = format!("{}:", tc.name);
        let human_size = &tc.human_size;
        let files = tc.files;
        let path_disp = tc.path.display();
        writeln!(
            stdout,
            "  {label:<24} {human_size:>10} ({files} files) [xtoolbox] -> {path_disp}"
        )?;
    }
    writeln!(
        stdout,
        "total xdev cache: {} | toolchain cache: {} | combined: {}",
        report.xdev_total_human, report.toolchain_total_human, report.combined_total_human
    )
}

/// Renders a human-readable [`CacheCleanReport`] summary to `stdout`.
///
/// # Errors
///
/// Returns [`std::io::Error`] if writing to `stdout` fails.
pub fn write_human_cache_clean(
    report: &CacheCleanReport,
    stdout: &mut dyn Write,
) -> std::io::Result<()> {
    writeln!(
        stdout,
        "cache clean ({}): reclaimed {} across {} target(s)",
        report.mode,
        report.reclaimed_human,
        report.removed.len()
    )?;
    for item in &report.removed {
        writeln!(
            stdout,
            "  removed {}: {} -> {}",
            item.name,
            item.reclaimed_human,
            item.path.display()
        )?;
    }
    for skip in &report.skipped_locked {
        writeln!(
            stdout,
            "  skipped (locked by PID {}): {} ({})",
            skip.holder_pid,
            skip.path.display(),
            skip.reason
        )?;
    }
    Ok(())
}

fn clean_all_caches(
    cwd: &Path,
    env: &EnvSnapshot,
    cache_dir_override: Option<&Path>,
) -> Result<CacheCleanReport, XdevError> {
    let cwd_build_root = resolve_build_root(cwd, env);
    let shared_root = resolve_shared_cache_dir(env, &cwd_build_root);
    let project_builds = collect_project_build_entries(cwd, env, &shared_root, None)?;

    let mut removed = Vec::new();
    let mut skipped_locked = Vec::new();
    for entry in &project_builds {
        clean_build_dir_respecting_lock(
            &format!("project:{}", entry.name),
            &entry.path,
            &mut removed,
            &mut skipped_locked,
        )?;
    }
    let any_build_locked = !skipped_locked.is_empty();
    let any_download_locked =
        clean_shared_downloads_respecting_locks(&shared_root, &mut removed, &mut skipped_locked)?;

    let frameworks_dir = shared_root.join("frameworks");
    if frameworks_dir.exists() {
        if any_build_locked || any_download_locked {
            skipped_locked.push(CacheCleanSkip {
                path: frameworks_dir,
                holder_pid: "active".to_owned(),
                reason:
                    "skipped shared XCFrameworks while an active build or download lock is held"
                        .to_owned(),
            });
        } else {
            clean_unlocked_dir("shared xcframeworks", &frameworks_dir, &mut removed)?;
        }
    }

    let remote_dir = cache_dir_override.map_or_else(
        || shared_root.join("remote-binary-cache"),
        Path::to_path_buf,
    );
    if remote_dir.exists() {
        clean_unlocked_dir("remote binary cache", &remote_dir, &mut removed)?;
    }

    let reclaimed_bytes = removed
        .iter()
        .fold(0_u64, |acc, r| acc.saturating_add(r.reclaimed_bytes));
    Ok(CacheCleanReport {
        mode: "all".to_owned(),
        removed,
        skipped_locked,
        reclaimed_bytes,
        reclaimed_human: format_human_bytes(reclaimed_bytes),
    })
}

fn collect_project_build_entries(
    cwd: &Path,
    env: &EnvSnapshot,
    shared_root: &Path,
    project_filter: Option<&Path>,
) -> Result<Vec<CacheEntryUsage>, XdevError> {
    if let Some(proj) = project_filter {
        let root = resolve_build_root(proj, env);
        let entry = measure_build_entry(&project_cache_key(proj), &root)?;
        return Ok(vec![entry]);
    }
    let mut seen_paths = BTreeSet::new();
    let mut entries = Vec::new();
    let base_projects = resolve_cache_base(env)
        .unwrap_or_else(|| shared_root.to_path_buf())
        .join("projects");
    if base_projects.is_dir() {
        let rd = fs::read_dir(&base_projects).map_err(|err| XdevError::io(&base_projects, &err))?;
        let mut child_dirs = Vec::new();
        for item in rd.flatten() {
            let p = item.path();
            if p.is_dir() {
                child_dirs.push(p);
            }
        }
        child_dirs.sort();
        for key_dir in child_dirs {
            let key_name = key_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project")
                .to_owned();
            let build_dir = key_dir.join("build");
            if build_dir.exists() && seen_paths.insert(dedup_key(&build_dir)) {
                entries.push(measure_build_entry(&key_name, &build_dir)?);
            }
        }
    }
    let cwd_build = resolve_build_root(cwd, env);
    if cwd_build.exists() && seen_paths.insert(dedup_key(&cwd_build)) {
        entries.push(measure_build_entry(&project_cache_key(cwd), &cwd_build)?);
    }
    Ok(entries)
}

fn collect_toolchain_cache_entries(env: &EnvSnapshot) -> Result<Vec<CacheEntryUsage>, XdevError> {
    let mut candidates: Vec<(&str, PathBuf)> = Vec::new();
    if let Some(dir) = &env.xtoolbox_cache_dir {
        candidates.push(("xtoolbox cache", dir.clone()));
    } else if let Some(xdg) = &env.xdg_cache_home {
        candidates.push(("xtoolbox cache", xdg.join("xtoolbox")));
    } else if let Some(home) = &env.home {
        candidates.push(("xtoolbox cache", home.join(".cache/xtoolbox")));
    }
    if let Some(dir) = &env.xtoolbox_data_dir {
        candidates.push(("xtoolbox toolchains", dir.clone()));
    } else if let Some(xdg) = &env.xdg_data_home {
        candidates.push(("xtoolbox toolchains", xdg.join("xtoolbox")));
    } else if let Some(home) = &env.home {
        candidates.push(("xtoolbox toolchains", home.join(".local/share/xtoolbox")));
    }
    if let Some(tb_home) = &env.xtoolbox_home {
        candidates.push(("xtoolbox home cache", tb_home.join("cache")));
        candidates.push(("xtoolbox home data", tb_home.join("data")));
    }

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (label, path) in candidates {
        if !seen.insert(dedup_key(&path)) {
            continue;
        }
        if path.exists() || out.is_empty() {
            out.push(measure_dir_entry(label, &path)?);
        }
    }
    Ok(out)
}

fn dedup_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn measure_build_entry(name: &str, path: &Path) -> Result<CacheEntryUsage, XdevError> {
    let (bytes, files, exists) = sum_path_stats(path, 0)?;
    let lock_path = path.join(BUILD_LOCK_FILENAME);
    let holder = active_lock_holder_pid(&lock_path);
    Ok(CacheEntryUsage {
        name: name.to_owned(),
        path: path.to_path_buf(),
        bytes,
        human_size: format_human_bytes(bytes),
        files,
        exists,
        locked: holder.is_some(),
        lock_holder_pid: holder,
    })
}

fn measure_dir_entry(name: &str, path: &Path) -> Result<CacheEntryUsage, XdevError> {
    let (bytes, files, exists) = sum_path_stats(path, 0)?;
    Ok(CacheEntryUsage {
        name: name.to_owned(),
        path: path.to_path_buf(),
        bytes,
        human_size: format_human_bytes(bytes),
        files,
        exists,
        locked: false,
        lock_holder_pid: None,
    })
}

fn measure_shared_downloads_entry(shared_root: &Path) -> Result<CacheEntryUsage, XdevError> {
    if !shared_root.exists() {
        return Ok(CacheEntryUsage {
            name: "shared downloads".to_owned(),
            path: shared_root.to_path_buf(),
            bytes: 0,
            human_size: format_human_bytes(0),
            files: 0,
            exists: false,
            locked: false,
            lock_holder_pid: None,
        });
    }
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut holder: Option<String> = None;
    let rd = fs::read_dir(shared_root).map_err(|err| XdevError::io(shared_root, &err))?;
    for item in rd.flatten() {
        let p = item.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if p.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        {
            if holder.is_none() {
                holder = active_lock_holder_pid(&p);
            }
            continue;
        }
        bytes = bytes.saturating_add(meta.len());
        files = files.saturating_add(1);
    }
    Ok(CacheEntryUsage {
        name: "shared downloads".to_owned(),
        path: shared_root.to_path_buf(),
        bytes,
        human_size: format_human_bytes(bytes),
        files,
        exists: true,
        locked: holder.is_some(),
        lock_holder_pid: holder,
    })
}

fn sum_path_stats(path: &Path, depth: usize) -> Result<(u64, u64, bool), XdevError> {
    if depth >= DIR_WALK_DEPTH_MAX {
        return Ok((0, 0, path.exists()));
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0, false)),
        Err(err) => return Err(XdevError::io(path, &err)),
    };
    if meta.file_type().is_symlink() {
        return Ok((0, 0, true));
    }
    if meta.is_file() {
        return Ok((meta.len(), 1, true));
    }
    if !meta.is_dir() {
        return Ok((0, 0, true));
    }
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;
    let rd = fs::read_dir(path).map_err(|err| XdevError::io(path, &err))?;
    for entry in rd {
        let Ok(entry) = entry else {
            continue;
        };
        let (sub_b, sub_f, _) = sum_path_stats(&entry.path(), depth.saturating_add(1))?;
        total_bytes = total_bytes.saturating_add(sub_b);
        total_files = total_files.saturating_add(sub_f);
    }
    Ok((total_bytes, total_files, true))
}

fn active_lock_holder_pid(lock_path: &Path) -> Option<String> {
    if fs::symlink_metadata(lock_path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Some("symlink".to_owned());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .ok()?;
    match file.try_lock() {
        Ok(()) => None,
        Err(TryLockError::WouldBlock) => Some(read_lock_holder_pid(lock_path)),
        Err(_) => Some("unknown".to_owned()),
    }
}

pub(crate) fn acquire_lock_nonblocking(
    lock_path: &Path,
) -> Result<Result<File, String>, XdevError> {
    if fs::symlink_metadata(lock_path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Ok(Err("symlink".to_owned()));
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|err| XdevError::io(lock_path, &err))?;
    match file.try_lock() {
        Ok(()) => Ok(Ok(file)),
        Err(TryLockError::WouldBlock) => Ok(Err(read_lock_holder_pid(lock_path))),
        Err(TryLockError::Error(err)) => Err(XdevError::io(lock_path, &err)),
    }
}

fn clean_build_dir_respecting_lock(
    label: &str,
    build_dir: &Path,
    removed: &mut Vec<CacheCleanRemoved>,
    skipped_locked: &mut Vec<CacheCleanSkip>,
) -> Result<(), XdevError> {
    if !build_dir.exists() {
        return Ok(());
    }
    let lock_path = build_dir.join(BUILD_LOCK_FILENAME);
    let guard = match acquire_lock_nonblocking(&lock_path)? {
        Ok(file) => file,
        Err(holder_pid) => {
            skipped_locked.push(CacheCleanSkip {
                path: build_dir.to_path_buf(),
                holder_pid,
                reason: format!("active process holds {BUILD_LOCK_FILENAME}"),
            });
            return Ok(());
        }
    };
    let (bytes, _, _) = sum_path_stats(build_dir, 0)?;
    remove_dir_children_except(build_dir, BUILD_LOCK_FILENAME)?;
    drop(guard);
    if lock_path.exists() {
        fs::remove_file(&lock_path).map_err(|err| XdevError::io(&lock_path, &err))?;
    }
    drop(fs::remove_dir(build_dir));
    removed.push(CacheCleanRemoved {
        name: label.to_owned(),
        path: build_dir.to_path_buf(),
        reclaimed_bytes: bytes,
        reclaimed_human: format_human_bytes(bytes),
    });
    Ok(())
}

fn clean_unlocked_dir(
    label: &str,
    dir: &Path,
    removed: &mut Vec<CacheCleanRemoved>,
) -> Result<(), XdevError> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(XdevError::io(dir, &err)),
    };
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    let (bytes, _, _) = sum_path_stats(dir, 0)?;
    remove_tree_no_symlink_follow(dir, 0)?;
    removed.push(CacheCleanRemoved {
        name: label.to_owned(),
        path: dir.to_path_buf(),
        reclaimed_bytes: bytes,
        reclaimed_human: format_human_bytes(bytes),
    });
    Ok(())
}

struct SharedDownloadScan {
    files: Vec<(PathBuf, u64)>,
    locks: Vec<PathBuf>,
}

fn scan_shared_download_entries(shared_root: &Path) -> Result<SharedDownloadScan, XdevError> {
    let rd = fs::read_dir(shared_root).map_err(|err| XdevError::io(shared_root, &err))?;
    let mut files = Vec::new();
    let mut locks = Vec::new();
    for item in rd.flatten() {
        let p = item.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if p.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        {
            locks.push(p);
        } else {
            files.push((p, meta.len()));
        }
    }
    Ok(SharedDownloadScan { files, locks })
}

fn clean_shared_downloads_respecting_locks(
    shared_root: &Path,
    removed: &mut Vec<CacheCleanRemoved>,
    skipped_locked: &mut Vec<CacheCleanSkip>,
) -> Result<bool, XdevError> {
    if !shared_root.is_dir() {
        return Ok(false);
    }
    let scan = scan_shared_download_entries(shared_root)?;
    let mut locked_stems = BTreeSet::new();
    let mut guards = Vec::new();
    for lock_path in &scan.locks {
        let stem = lock_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.strip_suffix(".lock"))
            .unwrap_or("")
            .to_owned();
        match acquire_lock_nonblocking(lock_path)? {
            Ok(file) => guards.push(file),
            Err(holder_pid) => {
                if !stem.is_empty() {
                    locked_stems.insert(stem);
                }
                skipped_locked.push(CacheCleanSkip {
                    path: lock_path.clone(),
                    holder_pid,
                    reason: "active download/extraction lock held".to_owned(),
                });
            }
        }
    }
    let mut reclaimed = 0u64;
    for (p, len) in scan.files {
        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let protected = locked_stems
            .iter()
            .any(|stem| fname.starts_with(&format!("{stem}.")));
        if !protected {
            fs::remove_file(&p).map_err(|err| XdevError::io(&p, &err))?;
            reclaimed = reclaimed.saturating_add(len);
        }
    }
    drop(guards);
    for lock_path in scan.locks {
        let stem = lock_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.strip_suffix(".lock"))
            .unwrap_or("");
        if !locked_stems.contains(stem) {
            drop(fs::remove_file(&lock_path));
        }
    }
    if reclaimed > 0 {
        removed.push(CacheCleanRemoved {
            name: "shared downloads".to_owned(),
            path: shared_root.to_path_buf(),
            reclaimed_bytes: reclaimed,
            reclaimed_human: format_human_bytes(reclaimed),
        });
    }
    Ok(!locked_stems.is_empty())
}

fn remove_dir_children_except(dir: &Path, keep_name: &str) -> Result<(), XdevError> {
    let rd = fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))?;
    for entry in rd {
        let entry = entry.map_err(|err| XdevError::io(dir, &err))?;
        if entry.file_name() == keep_name {
            continue;
        }
        remove_tree_no_symlink_follow(&entry.path(), 0)?;
    }
    Ok(())
}

fn remove_tree_no_symlink_follow(path: &Path, depth: usize) -> Result<(), XdevError> {
    if depth >= DIR_WALK_DEPTH_MAX {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "directory depth exceeded {DIR_WALK_DEPTH_MAX} at {}",
                path.display()
            ),
        ));
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(XdevError::io(path, &err)),
    };
    if meta.file_type().is_symlink() || meta.is_file() {
        return fs::remove_file(path).map_err(|err| XdevError::io(path, &err));
    }
    if meta.is_dir() {
        let rd = fs::read_dir(path).map_err(|err| XdevError::io(path, &err))?;
        for entry in rd {
            let entry = entry.map_err(|err| XdevError::io(path, &err))?;
            remove_tree_no_symlink_follow(&entry.path(), depth.saturating_add(1))?;
        }
        fs::remove_dir(path).map_err(|err| XdevError::io(path, &err))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn format_human_bytes_formats_iec_units_deterministically() {
        assert_eq!(format_human_bytes(0), "0 B");
        assert_eq!(format_human_bytes(512), "512 B");
        assert_eq!(format_human_bytes(1024), "1.0 KiB");
        assert_eq!(format_human_bytes(1_572_864), "1.5 MiB");
        assert_eq!(format_human_bytes(2_147_483_648), "2.0 GiB");
    }

    #[cfg(unix)]
    fn setup_cache_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf, EnvSnapshot) {
        let proj_a = root.join("app-a");
        let proj_b = root.join("app-b");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_b).unwrap();
        let cache_dir = root.join("xdg-cache/xdev");
        let xtb_cache = root.join("xtb-cache");
        let xtb_data = root.join("xtb-data");
        fs::create_dir_all(cache_dir.join("frameworks/React.xcframework")).unwrap();
        fs::write(
            cache_dir.join("frameworks/React.xcframework/bin"),
            vec![1u8; 2048],
        )
        .unwrap();
        fs::write(cache_dir.join("hermes.tar.gz"), vec![2u8; 1024]).unwrap();
        fs::create_dir_all(cache_dir.join("remote-binary-cache")).unwrap();
        fs::write(
            cache_dir.join("remote-binary-cache/obj.tar.gz"),
            vec![3u8; 512],
        )
        .unwrap();
        fs::create_dir_all(&xtb_cache).unwrap();
        fs::write(xtb_cache.join("download.tmp"), vec![4u8; 4096]).unwrap();
        fs::create_dir_all(&xtb_data).unwrap();
        fs::write(xtb_data.join("swift.img"), vec![5u8; 8192]).unwrap();
        let env = EnvSnapshot {
            xtoolbox_data_dir: Some(xtb_data),
            xtoolbox_cache_dir: Some(xtb_cache),
            xdev_cache_dir: Some(cache_dir),
            ..EnvSnapshot::default()
        };
        let build_a = resolve_build_root(&proj_a, &env);
        let build_b = resolve_build_root(&proj_b, &env);
        fs::create_dir_all(&build_a).unwrap();
        fs::create_dir_all(&build_b).unwrap();
        fs::write(build_a.join("app.o"), vec![7u8; 3072]).unwrap();
        fs::write(build_b.join("app.o"), vec![8u8; 1024]).unwrap();
        (proj_a, proj_b, build_b, env)
    }

    #[cfg(unix)]
    #[test]
    fn cache_du_and_clean_respect_active_build_locks_and_keep_toolchain_caches() {
        let dir = TempDir::new().unwrap();
        let (proj_a, _proj_b, build_b, env) = setup_cache_fixture(dir.path());
        let build_a = resolve_build_root(&proj_a, &env);
        let cache_dir = env.xdev_cache_dir.as_ref().unwrap();
        let xtb_cache = env.xtoolbox_cache_dir.as_ref().unwrap();
        let xtb_data = env.xtoolbox_data_dir.as_ref().unwrap();

        let lock_b_path = build_b.join(BUILD_LOCK_FILENAME);
        let mut lock_b = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_b_path)
            .unwrap();
        lock_b.try_lock().unwrap();
        lock_b.write_all(b"987654\n").unwrap();
        lock_b.flush().unwrap();

        let report = inspect_cache_du(&proj_a, &env, None, None).unwrap();
        assert_eq!(report.project_builds.len(), 2);
        assert_eq!(report.shared_xcframeworks.bytes, 2048);
        assert_eq!(report.shared_downloads.bytes, 1024);
        assert_eq!(report.remote_binary_cache.bytes, 512);
        assert_eq!(report.toolchain_total_bytes, 12_288);
        assert!(
            report
                .project_builds
                .iter()
                .any(|p| p.locked && p.lock_holder_pid.as_deref() == Some("987654"))
        );

        let mut du_out = Vec::new();
        write_human_cache_du(&report, &mut du_out).unwrap();
        let du_text = String::from_utf8(du_out).unwrap();
        assert!(du_text.contains("shared xcframeworks"), "{du_text}");
        assert!(du_text.contains("xtoolbox"), "{du_text}");

        let clean_a = clean_caches(&proj_a, &env, Some(&proj_a), false, None).unwrap();
        assert!(!build_a.exists());
        assert_eq!(clean_a.reclaimed_bytes, 3072);

        let clean_all = clean_caches(&proj_a, &env, None, true, None).unwrap();
        assert!(build_b.join("app.o").is_file());
        assert!(cache_dir.join("frameworks/React.xcframework/bin").is_file());
        assert_eq!(clean_all.skipped_locked.len(), 2);

        lock_b.unlock().unwrap();
        drop(lock_b);
        let clean_unlocked = clean_caches(&proj_a, &env, None, true, None).unwrap();
        assert_eq!(clean_unlocked.skipped_locked, Vec::<CacheCleanSkip>::new());
        assert!(!build_b.exists());
        assert!(!cache_dir.join("frameworks").exists());
        assert!(xtb_cache.join("download.tmp").is_file());
        assert!(xtb_data.join("swift.img").is_file());
    }
}
