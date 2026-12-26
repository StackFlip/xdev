//! Safe isolated build-root writer, Header Overlays, and SwiftPM manifest generation (ADR-002).
//!
//! Enforces strict canonical containment inside `.xdev/build/` so generated files and header
//! symlinks can never follow a symlink into `node_modules/` or user source files.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{ErrorCode, XdevError};

/// Retry an interrupted operation without restarting completed I/O.
///
/// # Errors
///
/// Returns the first non-interruption error or the last interruption after the retry limit.
pub fn retry_interrupted<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const RETRIES_MAX: usize = 32;
    for _ in 0..RETRIES_MAX {
        match operation() {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
    operation()
}

/// Default `.gitignore` written inside `<project_dir>/.xdev/` when created by `xdev`.
pub const XDEV_GITIGNORE_CONTENT: &str =
    "# Automatically created by xdev.\n*\n!podspecs.lock.json\n";

/// Standard `Cache Directory Tag` (`CACHEDIR.TAG`) written inside cache roots created by `xdev`.
pub const CACHEDIR_TAG_CONTENT: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by xdev.\n\
# For information about cache directory tags, see:\n\
#   https://bford.info/cachedir/\n";

/// Writes `content` to `<dir>/<file_name>` only if it does not yet exist, refusing symlinks.
fn write_marker_if_absent(dir: &Path, file_name: &str, content: &str) -> Result<(), XdevError> {
    let dir_meta = fs::symlink_metadata(dir).map_err(|err| XdevError::io(dir, &err))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("refusing non-directory marker parent: {}", dir.display()),
        ));
    }
    let path = dir.join(file_name);
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => file
            .write_all(content.as_bytes())
            .map_err(|err| XdevError::io(&path, &err)),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let existing =
                fs::symlink_metadata(&path).map_err(|meta_err| XdevError::io(&path, &meta_err))?;
            if existing.file_type().is_symlink() {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("refusing symlink at marker path: {}", path.display()),
                ));
            }
            Ok(())
        }
        Err(err) => Err(XdevError::io(&path, &err)),
    }
}

/// Ensures `cache_dir` contains a standard `CACHEDIR.TAG` marker if not already present.
///
/// # Errors
///
/// Returns [`XdevError`] if `cache_dir` or `CACHEDIR.TAG` is a symlink or cannot be written.
pub fn ensure_cachedir_tag(cache_dir: &Path) -> Result<(), XdevError> {
    write_marker_if_absent(cache_dir, "CACHEDIR.TAG", CACHEDIR_TAG_CONTENT)
}

/// Ensures `<xdev_dir>/.gitignore` and `<xdev_dir>/CACHEDIR.TAG` exist, leaving any custom
/// existing files untouched.
///
/// # Errors
///
/// Returns [`XdevError`] if `xdev_dir` or either marker path is a symlink or cannot be written.
pub fn ensure_xdev_dir_markers(xdev_dir: &Path) -> Result<(), XdevError> {
    write_marker_if_absent(xdev_dir, ".gitignore", XDEV_GITIGNORE_CONTENT)?;
    ensure_cachedir_tag(xdev_dir)
}

/// Populates `.gitignore` and `CACHEDIR.TAG` markers on recognized `.xdev` or per-project cache ancestors.
fn mark_known_cache_ancestors(canonical_root: &Path) -> Result<(), XdevError> {
    if let Some(xdev_dir) = canonical_root
        .ancestors()
        .find(|p| p.file_name() == Some(OsStr::new(".xdev")))
    {
        ensure_xdev_dir_markers(xdev_dir)?;
        return Ok(());
    }
    for proj_dir in canonical_root.ancestors() {
        if let Some(projects_dir) = proj_dir.parent()
            && projects_dir.file_name() == Some(OsStr::new("projects"))
        {
            ensure_cachedir_tag(proj_dir)?;
            if let Some(cache_base) = projects_dir.parent()
                && fs::symlink_metadata(cache_base)
                    .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
            {
                ensure_cachedir_tag(cache_base)?;
            }
        }
    }
    Ok(())
}

// Resolve aliases without following the final directory entry.
fn resolve_slot(candidate: &Path) -> Result<PathBuf, XdevError> {
    let invalid = || XdevError::new(ErrorCode::InvalidArgument, "invalid output path");
    let mut ancestor = candidate.parent().ok_or_else(invalid)?;
    while let Err(err) = fs::symlink_metadata(ancestor) {
        if err.kind() != io::ErrorKind::NotFound {
            return Err(XdevError::io(ancestor, &err));
        }
        ancestor = ancestor.parent().ok_or_else(invalid)?;
    }
    let real = fs::canonicalize(ancestor).map_err(|err| XdevError::io(ancestor, &err))?;
    let suffix = candidate.strip_prefix(ancestor).map_err(|_| invalid())?;
    if suffix.components().any(|part| part == Component::ParentDir) {
        return Err(invalid());
    }
    Ok(real.join(suffix))
}

/// Resolves a user-selected output before creating any missing parent directories.
///
/// # Errors
///
/// Rejects symlinks at the destination and writes into the input app or dependencies.
pub fn artifact_destination(app: &Path, output: &Path) -> Result<PathBuf, XdevError> {
    let src = fs::canonicalize(app).map_err(|err| XdevError::io(app, &err))?;
    let absolute = std::path::absolute(output).map_err(|err| XdevError::io(output, &err))?;
    let dest = resolve_slot(&absolute)?;
    if dest.is_symlink()
        || dest.starts_with(&src)
        || src.starts_with(&dest)
        || dest
            .components()
            .any(|part| part.as_os_str() == "node_modules")
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "unsafe or overlapping artifact destination: {}",
                output.display()
            ),
        ));
    }
    Ok(dest)
}

fn create_unique<T>(
    parent: &Path,
    create: impl Fn(&Path) -> io::Result<T>,
) -> Result<(PathBuf, T), XdevError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    const ATTEMPTS_MAX: usize = 64;
    fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
    for _ in 0..ATTEMPTS_MAX {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".xdev-stage-{}-{id}", std::process::id()));
        match create(&path) {
            Ok(value) => return Ok((path, value)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(XdevError::io(&path, &err)),
        }
    }
    Err(XdevError::new(
        ErrorCode::IoError,
        "cannot reserve a unique staging path",
    ))
}

/// Private scratch directory. Only remove directories this process successfully created.
#[derive(Debug)]
pub struct StagingDir(PathBuf);

impl StagingDir {
    /// Reserves a new directory under the given parent.
    ///
    /// # Errors
    ///
    /// Returns an error if the private directory cannot be created.
    pub fn create(parent: &Path) -> Result<Self, XdevError> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        let (path, ()) = create_unique(parent, |path| builder.create(path))?;
        Ok(Self(path))
    }

    /// Returns the private staging directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

thread_local! {
    static STAGED_FILES_SYNCED: Cell<u64> = const { Cell::new(0) };
}

/// Counts the staged files the current thread has forced to stable storage.
///
/// Tests compare it around a writer to prove which side of the durability boundary it is on.
#[must_use]
pub fn staged_files_synced() -> u64 {
    STAGED_FILES_SYNCED.get()
}

/// Whether a staged file must survive a power loss once it is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Durability {
    /// Synced before the rename: something later trusts the file without comparing its bytes.
    Synced,
    /// Not synced: the next build compares the bytes and rewrites whatever a crash damaged.
    Regenerable,
}

/// Exclusive sibling file removed on any failure before publication.
#[derive(Debug)]
pub struct StagedFile {
    path: PathBuf,
    published: bool,
}

impl StagedFile {
    /// Reserves a new file in the destination directory with explicit permissions.
    ///
    /// # Errors
    ///
    /// Returns an error if the temporary file cannot be created.
    pub fn create_with_mode(dest: &Path, mode: u32) -> Result<(Self, File), XdevError> {
        let parent = dest.parent().ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidArgument,
                "output file has no parent directory",
            )
        })?;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, mode);
        let (path, file) = create_unique(parent, |path| opts.open(path))?;
        let staged = Self {
            path,
            published: false,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(|err| XdevError::io(&staged.path, &err))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok((staged, file))
    }

    /// Reserves a new file in the destination directory without following existing links (`0o600`).
    ///
    /// # Errors
    ///
    /// Returns an error if the temporary file cannot be created.
    pub fn create(dest: &Path) -> Result<(Self, File), XdevError> {
        Self::create_with_mode(dest, 0o600)
    }

    /// Returns the temporary file path for validation before publication.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically replaces the destination with the completed file.
    ///
    /// # Errors
    ///
    /// Returns an error if the atomic rename fails.
    pub fn publish(mut self, dest: &Path) -> Result<(), XdevError> {
        fs::rename(&self.path, dest).map_err(|err| XdevError::io(dest, &err))?;
        self.published = true;
        Ok(())
    }

    /// Writes and syncs a complete file with explicit permissions before replacing its destination.
    ///
    /// # Errors
    ///
    /// Returns an error if creating, writing, syncing or publishing the file fails.
    pub fn write_with_mode(dest: &Path, bytes: &[u8], mode: u32) -> Result<(), XdevError> {
        Self::write_staged(dest, bytes, mode, Durability::Synced)
    }

    fn write_staged(
        dest: &Path,
        bytes: &[u8],
        mode: u32,
        durability: Durability,
    ) -> Result<(), XdevError> {
        let (stage, mut file) = Self::create_with_mode(dest, mode)?;
        file.write_all(bytes)
            .map_err(|err| XdevError::io(dest, &err))?;
        if durability == Durability::Synced {
            file.sync_all().map_err(|err| XdevError::io(dest, &err))?;
            STAGED_FILES_SYNCED.set(STAGED_FILES_SYNCED.get().saturating_add(1));
        }
        stage.publish(dest)
    }

    /// Writes and syncs a complete file (`0o600`) before replacing its destination.
    ///
    /// # Errors
    ///
    /// Returns an error if creating, writing, syncing or publishing the file fails.
    pub fn write(dest: &Path, bytes: &[u8]) -> Result<(), XdevError> {
        Self::write_with_mode(dest, bytes, 0o600)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.published {
            drop(fs::remove_file(&self.path));
        }
    }
}

fn ensure_readable_output_mode(path: &Path, meta: &fs::Metadata) -> Result<(), XdevError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let cur = meta.permissions().mode() & 0o777;
        if (cur & 0o444) != 0o444 {
            fs::set_permissions(path, fs::Permissions::from_mode(cur | 0o644))
                .map_err(|err| XdevError::io(path, &err))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, meta);
    Ok(())
}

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

const COMPARE_BUFFER_BYTES: usize = 8192;

/// A short read, trailing data or an I/O error requires a fresh staged write.
fn matches_output(mut reader: impl Read, bytes: &[u8]) -> bool {
    let mut buffer = [0_u8; COMPARE_BUFFER_BYTES];
    for chunk in bytes.chunks(COMPARE_BUFFER_BYTES) {
        let Some(part) = buffer.get_mut(..chunk.len()) else {
            return false;
        };
        if reader.read_exact(part).is_err() || part != chunk {
            return false;
        }
    }
    // The file may have grown since the metadata check.
    matches!(retry_interrupted(|| reader.read(&mut [0])), Ok(0))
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
        if root.is_symlink()
            || root
                .ancestors()
                .any(|p| p.ends_with(".xdev") && p.is_symlink())
        {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "refusing symlinked build root",
            ));
        }
        fs::create_dir_all(root).map_err(|err| XdevError::io(root, &err))?;
        let canonical_root = fs::canonicalize(root).map_err(|err| XdevError::io(root, &err))?;
        mark_known_cache_ancestors(&canonical_root)?;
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
        let candidate = self.checked_slot(target)?;
        if candidate.is_symlink() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("refusing symlink at output path: {}", target.display()),
            ));
        }
        Ok(candidate)
    }

    // Canonicalize existing parents, including macOS /tmp and /var aliases. Never
    // resolve the final slot: a header link must be replaceable even if dangling.
    fn checked_slot(&self, target: &Path) -> Result<PathBuf, XdevError> {
        let candidate = self.canonical_root.join(target);
        let invalid = || {
            XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "refusing path at or outside build root: {}",
                    target.display()
                ),
            )
        };
        if candidate.components().any(|c| c == Component::ParentDir) {
            return Err(invalid());
        }
        let resolved = resolve_slot(&candidate)?;
        if !resolved.starts_with(self.path()) || resolved == self.path() {
            return Err(invalid());
        }
        Ok(resolved)
    }

    /// Writes `bytes` to `target` only if changed, guaranteeing `target` never escapes the root.
    ///
    /// A new file is synced before it is published, so it survives a power loss.
    ///
    /// Ensures staged build outputs carry world-readable `0o644` permissions on Unix while
    /// preserving any existing execute bits on cached files.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if containment fails or filesystem I/O fails.
    pub fn write_if_changed(&self, target: &Path, bytes: &[u8]) -> Result<PathBuf, XdevError> {
        self.write_changed(target, bytes, Durability::Synced)
    }

    /// Like [`Self::write_if_changed`], but does not sync: a power loss can leave `target` empty,
    /// truncated or missing. Readers still never see a partial file while the system is up.
    ///
    /// Only for build inputs that every build derives again and passes through this method before
    /// anything reads them, so the byte comparison repairs the damage. Files that a stamp, an
    /// existence check or a later read of the old contents trusts need [`Self::write_if_changed`].
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if containment fails or filesystem I/O fails.
    pub fn write_regenerable_if_changed(
        &self,
        target: &Path,
        bytes: &[u8],
    ) -> Result<PathBuf, XdevError> {
        self.write_changed(target, bytes, Durability::Regenerable)
    }

    fn write_changed(
        &self,
        target: &Path,
        bytes: &[u8],
        durability: Durability,
    ) -> Result<PathBuf, XdevError> {
        let dest = self.checked_slot(target)?;
        if let Ok(meta) = fs::symlink_metadata(&dest)
            && meta.is_file()
            && meta.len() == u64::try_from(bytes.len()).unwrap_or(u64::MAX)
            && let Ok(file) = File::open(&dest)
            && matches_output(file, bytes)
        {
            ensure_readable_output_mode(&dest, &meta)?;
            return Ok(dest);
        }
        StagedFile::write_staged(&dest, bytes, 0o644, durability)?;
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

        let dest = self.checked_slot(target)?;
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
}

/// React Native header layout detected inside the extracted `React.xcframework` folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactHeaderLayout {
    /// React Native <= 0.81 (flat `React.xcframework/Headers/` layout without VFS template).
    SynthesizedVfs,
    /// React Native 0.82–0.86 (`React-VFS-template.yaml`).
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

/// Generates RN header bridges (`React-VFS-template.yaml`, `ReactNativeHeaders.xcframework`, or
/// flat RN <= 0.81 fallback) plus bare-name `<React/...>` forwarding headers inside `output_root`.
///
/// # Errors
///
/// Returns [`XdevError`] when no supported RN header layout exists or writes fail.
pub fn prepare_react_header_bridge(
    output_root: &SafeOutputRoot,
    react_xcframework: &Path,
) -> Result<ReactHeaderBridge, XdevError> {
    prepare_react_header_bridge_with_rn_root(output_root, react_xcframework, None)
}

/// Generates RN header bridges with an optional `react-native` npm package root for RN <= 0.81
/// synthesized Clang VFS overlays plus bare-name `<React/...>` forwarding headers.
///
/// # Errors
///
/// Returns [`XdevError`] when no supported RN header layout exists or writes fail.
pub fn prepare_react_header_bridge_with_rn_root(
    output_root: &SafeOutputRoot,
    react_xcframework: &Path,
    rn_root: Option<&Path>,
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
    } else if let Some(rn_headers) = locate_rn_headers_dir(react_xcframework) {
        prepare_rn_headers_bridge(output_root, &rn_headers, &vfs_dest, &modulemap_dest)?
    } else if react_xcframework
        .join("Headers")
        .join("React_Core")
        .is_dir()
    {
        prepare_synthesized_vfs_bridge(
            output_root,
            react_xcframework,
            rn_root,
            &vfs_dest,
            &modulemap_dest,
        )?
    } else {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "neither React-VFS-template.yaml, ReactNativeHeaders.xcframework, nor React.xcframework/Headers/React_Core found near {}",
                react_xcframework.display()
            ),
        ));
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

fn write_app_delegate_modulemap(
    output_root: &SafeOutputRoot,
    react_xcframework: &Path,
    modulemap_dest: &Path,
) -> Result<(), XdevError> {
    let umbrella = react_xcframework
        .join("Headers")
        .join("React_RCTAppDelegate")
        .join("React_RCTAppDelegate-umbrella.h");
    let quoted_umbrella = serde_json::to_string(&umbrella.to_string_lossy())
        .unwrap_or_else(|_| format!("\"{}\"", umbrella.display()));
    let map_text = format!(
        "module React_RCTAppDelegate {{\n  umbrella header {quoted_umbrella}\n  export *\n}}\n"
    );
    output_root.write_regenerable_if_changed(modulemap_dest, map_text.as_bytes())?;
    Ok(())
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
    output_root.write_regenerable_if_changed(vfs_dest, expanded.as_bytes())?;
    write_app_delegate_modulemap(output_root, react_xcframework, modulemap_dest)?;
    Ok((
        ReactHeaderLayout::LegacyVfsTemplate,
        react_xcframework.join("Headers"),
    ))
}

fn locate_rn_headers_dir(react_xcframework: &Path) -> Option<PathBuf> {
    let parent = react_xcframework.parent()?;
    let rn_headers = locate_xcframework_subpath(
        &parent.join("ReactNativeHeaders.xcframework"),
        "Headers/module.modulemap",
    )
    .and_then(|map_path| map_path.parent().map(Path::to_path_buf))?;
    rn_headers
        .join("module.modulemap")
        .is_file()
        .then_some(rn_headers)
}

fn prepare_rn_headers_bridge(
    output_root: &SafeOutputRoot,
    rn_headers: &Path,
    vfs_dest: &Path,
    modulemap_dest: &Path,
) -> Result<(ReactHeaderLayout, PathBuf), XdevError> {
    let rn_map = rn_headers.join("module.modulemap");
    output_root.write_regenerable_if_changed(vfs_dest, b"{ 'version': 0, 'roots': [] }\n")?;
    let quoted_map = serde_json::to_string(&rn_map.to_string_lossy())
        .unwrap_or_else(|_| format!("\"{}\"", rn_map.display()));
    let bridge_map = format!("extern module React_RCTAppDelegate {quoted_map}\n");
    output_root.write_regenerable_if_changed(modulemap_dest, bridge_map.as_bytes())?;
    Ok((
        ReactHeaderLayout::ReactNativeHeadersXcframework,
        rn_headers.to_path_buf(),
    ))
}

/// Upper bound on virtual header entries emitted into a synthesized Clang VFS overlay.
const VFS_HEADERS_MAX: usize = 8_192;

/// Upper bound on directory recursion depth when scanning RN headers for a synthesized VFS.
const VFS_WALK_DEPTH_MAX: usize = 16;

const SKIP_TEST_DIRS: &[&str] = &["tests", "Tests", "__tests__", "android"];
const SKIP_REACT_ROOT_DIRS: &[&str] = &[
    "tests",
    "Tests",
    "__tests__",
    "android",
    "FBReactNativeSpec",
];
const SKIP_TREE_DIRS: &[&str] = &[
    "tests",
    "Tests",
    "__tests__",
    "iostests",
    "android",
    "cmake",
    "windows",
];

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn is_header_file_name(name: &OsStr) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("h") || ext.eq_ignore_ascii_case("hpp"))
}

#[derive(Default)]
struct VfsCollector {
    entries: BTreeMap<String, PathBuf>,
}

impl VfsCollector {
    fn insert_header(&mut self, virtual_path: String, real_path: PathBuf) -> Result<(), XdevError> {
        if self.entries.contains_key(&virtual_path) {
            return Ok(());
        }
        if self.entries.len() >= VFS_HEADERS_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("synthesized React VFS exceeds {VFS_HEADERS_MAX} headers"),
            ));
        }
        self.entries.insert(virtual_path, real_path);
        Ok(())
    }

    fn add_flat_dir(&mut self, prefix: &str, dir: &Path) -> Result<(), XdevError> {
        if !is_real_dir(dir) {
            return Ok(());
        }
        let entries = fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(dir, &err))?;
            let ft = entry.file_type().map_err(|err| XdevError::io(dir, &err))?;
            let name = entry.file_name();
            if !ft.is_symlink() && ft.is_file() && is_header_file_name(&name) {
                let vpath = format!("{prefix}/{}", name.to_string_lossy());
                self.insert_header(vpath, entry.path())?;
            }
        }
        Ok(())
    }

    fn add_flat_recursive(
        &mut self,
        prefix: &str,
        dir: &Path,
        skip_dirs: &[&str],
        depth: usize,
    ) -> Result<(), XdevError> {
        if !is_real_dir(dir) || depth > VFS_WALK_DEPTH_MAX {
            return Ok(());
        }
        let entries = fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(dir, &err))?;
            self.visit_flat_entry(&entry, prefix, skip_dirs, depth)?;
        }
        Ok(())
    }

    fn visit_flat_entry(
        &mut self,
        entry: &fs::DirEntry,
        prefix: &str,
        skip_dirs: &[&str],
        depth: usize,
    ) -> Result<(), XdevError> {
        let path = entry.path();
        let ft = entry
            .file_type()
            .map_err(|err| XdevError::io(&path, &err))?;
        if ft.is_symlink() {
            return Ok(());
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ft.is_dir() && !skip_dirs.contains(&name_str.as_ref()) {
            return self.add_flat_recursive(prefix, &path, skip_dirs, depth.saturating_add(1));
        }
        if ft.is_file() && is_header_file_name(&name) {
            self.insert_header(format!("{prefix}/{name_str}"), path)?;
        }
        Ok(())
    }

    fn add_tree(
        &mut self,
        prefix: &str,
        dir: &Path,
        handle_platform: bool,
        depth: usize,
    ) -> Result<(), XdevError> {
        if !is_real_dir(dir) || depth > VFS_WALK_DEPTH_MAX {
            return Ok(());
        }
        let entries = fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(dir, &err))?;
            self.visit_tree_entry(&entry, prefix, handle_platform, depth)?;
        }
        Ok(())
    }

    fn visit_tree_entry(
        &mut self,
        entry: &fs::DirEntry,
        prefix: &str,
        handle_platform: bool,
        depth: usize,
    ) -> Result<(), XdevError> {
        let path = entry.path();
        let ft = entry
            .file_type()
            .map_err(|err| XdevError::io(&path, &err))?;
        if ft.is_symlink() {
            return Ok(());
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ft.is_dir() {
            if SKIP_TREE_DIRS.contains(&name_str.as_ref()) {
                return Ok(());
            }
            if handle_platform && name_str == "platform" {
                let ios_dir = path.join("ios");
                let cxx_dir = path.join("cxx");
                let chosen = if is_real_dir(&ios_dir) {
                    ios_dir
                } else if is_real_dir(&cxx_dir) {
                    cxx_dir
                } else {
                    return Ok(());
                };
                return self.add_tree("", &chosen, false, depth.saturating_add(1));
            }
            let sub = if prefix.is_empty() {
                name_str.into_owned()
            } else {
                format!("{prefix}/{name_str}")
            };
            return self.add_tree(&sub, &path, handle_platform, depth.saturating_add(1));
        }
        if ft.is_file() && is_header_file_name(&name) {
            let vpath = if prefix.is_empty() {
                name_str.into_owned()
            } else {
                format!("{prefix}/{name_str}")
            };
            self.insert_header(vpath, path)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct VfsDirNode {
    dirs: BTreeMap<String, Self>,
    files: BTreeMap<String, PathBuf>,
}

impl VfsDirNode {
    fn insert(&mut self, virtual_path: &str, real_path: PathBuf) {
        let mut node = self;
        let mut parts = virtual_path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                node.files.insert(part.to_owned(), real_path);
                return;
            }
            node = node.dirs.entry(part.to_owned()).or_default();
        }
    }

    fn to_json_contents(&self) -> Vec<serde_json::Value> {
        let mut contents = Vec::with_capacity(self.dirs.len().saturating_add(self.files.len()));
        for (name, child) in &self.dirs {
            contents.push(serde_json::json!({
                "name": name,
                "type": "directory",
                "contents": child.to_json_contents(),
            }));
        }
        for (name, external) in &self.files {
            contents.push(serde_json::json!({
                "name": name,
                "type": "file",
                "external-contents": external.to_string_lossy(),
            }));
        }
        contents
    }
}

const REACT_POD_HEADER_DIRS: &[&str] = &[
    "React_Core",
    "React_RCTFabric",
    "React_RCTRuntime",
    "React_CoreModules",
    "React_RCTAnimation",
    "React_RCTBlob",
    "React_RCTImage",
    "React_RCTSettings",
    "React_RCTText",
    "React_RCTVibration",
];

fn populate_xc_pod_vfs_entries(
    collector: &mut VfsCollector,
    xc_headers: &Path,
) -> Result<(), XdevError> {
    const POD_NAMESPACES: &[(&str, &str)] = &[
        ("CoreModules", "React_CoreModules"),
        ("FBLazyVector", "FBLazyVector"),
        ("FBReactNativeSpec", "FBReactNativeSpec"),
        ("RCTAnimation", "React_RCTAnimation"),
        ("RCTBlob", "React_RCTBlob"),
        ("RCTDeprecation", "RCTDeprecation"),
        ("RCTImage", "React_RCTImage"),
        ("RCTRequired", "RCTRequired"),
        ("RCTSettings", "React_RCTSettings"),
        ("RCTText", "React_RCTText"),
        ("RCTTypeSafety", "RCTTypeSafety"),
        ("RCTVibration", "React_RCTVibration"),
        ("React_RCTAppDelegate", "React_RCTAppDelegate"),
        (
            "react/renderer/components/FBReactNativeSpec",
            "FBReactNativeSpec",
        ),
        ("react/renderer/components/rncore", "FBReactNativeSpec"),
    ];
    for (ns, pod) in POD_NAMESPACES {
        collector.add_flat_dir(ns, &xc_headers.join(pod))?;
    }
    for pod in REACT_POD_HEADER_DIRS {
        collector.add_flat_dir("React", &xc_headers.join(pod))?;
    }
    Ok(())
}

fn populate_rn_source_vfs_entries(
    collector: &mut VfsCollector,
    rn_root: &Path,
) -> Result<(), XdevError> {
    const LIBRARIES: &[&str] = &[
        "ActionSheetIOS",
        "Blob",
        "Image",
        "LinkingIOS",
        "NativeAnimation",
        "Network",
        "PushNotificationIOS",
        "Settings",
        "Text",
        "Vibration",
        "WebSocket",
    ];
    collector.add_flat_recursive("React", &rn_root.join("React"), SKIP_REACT_ROOT_DIRS, 0)?;
    for lib in LIBRARIES {
        collector.add_flat_recursive(
            "React",
            &rn_root.join("Libraries").join(lib),
            SKIP_TEST_DIRS,
            0,
        )?;
    }
    let rc = rn_root.join("ReactCommon");
    collector.add_tree("react", &rc.join("react"), true, 0)?;
    let tree_mappings: &[(&str, &str)] = &[
        ("react", "jsitooling/react"),
        ("ReactCommon", "callinvoker/ReactCommon"),
        ("ReactCommon", "runtimeexecutor/platform/ios/ReactCommon"),
        ("ReactCommon", "runtimeexecutor/ReactCommon"),
        ("ReactCommon", "react/nativemodule/core/ReactCommon"),
        ("jsi", "jsi/jsi"),
        ("jsireact", "jsiexecutor/jsireact"),
        ("cxxreact", "cxxreact"),
        ("jserrorhandler", "jserrorhandler"),
        ("jsinspector-modern", "jsinspector-modern"),
        ("logger", "logger"),
        ("oscompat", "oscompat"),
        ("reactperflogger", "reactperflogger/reactperflogger"),
        ("reactperflogger", "reactperflogger/fusebox"),
        ("hermes/inspector-modern", "hermes/inspector-modern"),
        ("yoga", "yoga/yoga"),
    ];
    for (prefix, rel) in tree_mappings {
        collector.add_tree(prefix, &rc.join(rel), false, 0)?;
    }
    collector.add_flat_recursive("reacthermes", &rc.join("hermes"), SKIP_TEST_DIRS, 0)
}

fn populate_xc_fallback_vfs_entries(
    collector: &mut VfsCollector,
    xc_headers: &Path,
) -> Result<(), XdevError> {
    const FALLBACKS: &[(&str, &str)] = &[
        ("ReactCommon", "ReactCommon"),
        ("jsi", "React_jsi"),
        ("cxxreact", "React_cxxreact"),
        ("yoga", "Yoga"),
        ("jserrorhandler", "React_jserrorhandler"),
        ("jsireact", "React_jsiexecutor"),
        ("logger", "React_logger"),
        ("oscompat", "React_oscompat"),
        ("reacthermes", "React_hermes"),
        ("reactperflogger", "React_perflogger"),
    ];
    for (ns, pod) in FALLBACKS {
        collector.add_flat_dir(ns, &xc_headers.join(pod))?;
    }
    Ok(())
}

fn prepare_synthesized_vfs_bridge(
    output_root: &SafeOutputRoot,
    react_xcframework: &Path,
    rn_root: Option<&Path>,
    vfs_dest: &Path,
    modulemap_dest: &Path,
) -> Result<(ReactHeaderLayout, PathBuf), XdevError> {
    let vfs_root = output_root.open_subdir(Path::new("ReactHeadersVfs"))?;
    let xc_headers = react_xcframework.join("Headers");
    let mut collector = VfsCollector::default();
    populate_xc_pod_vfs_entries(&mut collector, &xc_headers)?;
    if let Some(rn) = rn_root {
        populate_rn_source_vfs_entries(&mut collector, rn)?;
    } else {
        populate_xc_fallback_vfs_entries(&mut collector, &xc_headers)?;
    }

    let mut tree = VfsDirNode::default();
    for (vpath, rpath) in collector.entries {
        tree.insert(&vpath, rpath);
    }
    let root_obj = serde_json::json!({
        "version": 0,
        "case-sensitive": false,
        "roots": [{
            "name": vfs_root.path().to_string_lossy(),
            "type": "directory",
            "contents": tree.to_json_contents(),
        }],
    });
    let vfs_bytes = serde_json::to_vec_pretty(&root_obj).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed to serialize synthesized React VFS overlay: {err}"),
        )
    })?;
    output_root.write_regenerable_if_changed(vfs_dest, &vfs_bytes)?;
    write_app_delegate_modulemap(output_root, react_xcframework, modulemap_dest)?;
    Ok((
        ReactHeaderLayout::SynthesizedVfs,
        vfs_root.path().to_path_buf(),
    ))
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

fn is_forwardable_react_pod_header(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("h"))
        && (name.starts_with("RCT") || name.starts_with("UIView+") || name.starts_with("NS"))
        && name != "RCTComponentViewHelpers.h"
        && !name.ends_with("-umbrella.h")
}

fn write_forwarding_headers_from_dir(
    output_root: &SafeOutputRoot,
    source_dir: &Path,
    forwarding_dir: &Path,
    seen: &mut BTreeSet<String>,
    filter: fn(&str) -> bool,
) -> Result<(), XdevError> {
    let entries = fs::read_dir(source_dir).map_err(|err| XdevError::io(source_dir, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(source_dir, &err))?;
        let ft = entry
            .file_type()
            .map_err(|err| XdevError::io(&entry.path(), &err))?;
        if !ft.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if filter(name.as_ref()) && seen.insert(name.clone().into_owned()) {
            let content = format!("#import <React/{name}>\n");
            output_root.write_regenerable_if_changed(
                &forwarding_dir.join(&file_name),
                content.as_bytes(),
            )?;
        }
    }
    Ok(())
}

fn is_header_filename(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("h"))
}

fn write_react_forwarding_headers(
    output_root: &SafeOutputRoot,
    framework_headers: &Path,
    forwarding_dir: &Path,
) -> Result<(), XdevError> {
    let mut seen = BTreeSet::new();
    write_forwarding_headers_from_dir(
        output_root,
        framework_headers,
        forwarding_dir,
        &mut seen,
        is_header_filename,
    )?;
    for pod in REACT_POD_HEADER_DIRS {
        let pod_dir = framework_headers.join(pod);
        if is_real_dir(&pod_dir) {
            write_forwarding_headers_from_dir(
                output_root,
                &pod_dir,
                forwarding_dir,
                &mut seen,
                is_forwardable_react_pod_header,
            )?;
        }
    }
    Ok(())
}

fn directive_keyword(trimmed: &str) -> Option<&str> {
    trimmed.strip_prefix('#').map(str::trim_start)
}

fn is_cplusplus_ifdef_line(trimmed: &str) -> bool {
    let Some(dir) = directive_keyword(trimmed) else {
        return false;
    };
    if let Some(after) = dir.strip_prefix("ifdef")
        && after.starts_with(char::is_whitespace)
        && let Some(tail) = after.trim_start().strip_prefix("__cplusplus")
    {
        let clean = tail.trim_start();
        return clean.is_empty() || clean.starts_with("//") || clean.starts_with("/*");
    }
    if let Some(after) = dir.strip_prefix("if")
        && (after.starts_with(char::is_whitespace) || after.starts_with('('))
        && let Some(after_def) = after.trim_start().strip_prefix("defined")
        && let Some((cond, trailing)) = after_def
            .trim_start()
            .strip_prefix('(')
            .and_then(|s| s.split_once(')'))
    {
        let clean = trailing.trim_start();
        return cond.trim() == "__cplusplus"
            && (clean.is_empty() || clean.starts_with("//") || clean.starts_with("/*"));
    }
    false
}

fn strip_cplusplus_guarded_blocks(contents: &str) -> Option<String> {
    let mut out = String::with_capacity(contents.len());
    let mut cpp_guard_depth: usize = 0;
    let mut in_else_branch = false;
    for raw_line in contents.lines() {
        let trimmed = raw_line.trim();
        let dir = directive_keyword(trimmed);
        if cpp_guard_depth == 0 {
            if is_cplusplus_ifdef_line(trimmed) {
                cpp_guard_depth = 1;
                in_else_branch = false;
            } else {
                out.push_str(raw_line);
                out.push('\n');
            }
            continue;
        }
        let is_if_open = dir.is_some_and(|d| {
            d.starts_with("ifdef")
                || d.starts_with("ifndef")
                || d.strip_prefix("if")
                    .is_some_and(|r| r.starts_with(char::is_whitespace) || r.starts_with('('))
        });
        if is_if_open {
            cpp_guard_depth = cpp_guard_depth.saturating_add(1);
        } else if dir.is_some_and(|d| d.starts_with("endif")) {
            cpp_guard_depth -= 1;
            if cpp_guard_depth == 0 {
                in_else_branch = false;
            }
        } else if cpp_guard_depth == 1 && dir.is_some_and(|d| d.starts_with("else")) {
            in_else_branch = true;
        } else if in_else_branch {
            out.push_str(raw_line);
            out.push('\n');
        }
    }
    (cpp_guard_depth == 0).then_some(out)
}

/// Returns `true` if an Objective-C header contains no C++-only constructs and can be safely
/// exposed through a Swift bridging modulemap.
#[must_use]
pub fn is_swift_importable_objc_header(contents: &str) -> bool {
    const CXX_MARKERS: [&str; 11] = [
        "namespace ",
        "<react/",
        "#include <",
        "std::",
        "__cplusplus",
        "RCTViewComponentView",
        "Spec.h\"",
        "Spec.h>",
        "<RCTRequired/",
        "<RCTTypeSafety/",
        "<ReactCommon/",
    ];
    let Some(stripped) = strip_cplusplus_guarded_blocks(contents) else {
        return false;
    };
    let filtered: String = stripped
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !(trimmed.starts_with('#') && trimmed.contains("__has_include("))
        })
        .collect::<Vec<_>>()
        .join("\n");
    !CXX_MARKERS.iter().any(|marker| filtered.contains(marker))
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
        output_root
            .write_regenerable_if_changed(&swift_interop_dir.join(alias), body.as_bytes())?;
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
    const DESC_MARKER: &str = "extension expo.CppError: CustomStringConvertible";
    const DESC_NEEDLE: &str = "extension expo.CppError: CustomStringConvertible {\n  public var description: String {\n    return message\n  }\n}";
    const DESC_REPLACEMENT: &str = "internal protocol _XdevCppErrorDescribable: CustomStringConvertible {\n  var message: String { get }\n}\n\nextension _XdevCppErrorDescribable {\n  public var description: String {\n    return message\n  }\n}\n\nextension expo.CppError: _XdevCppErrorDescribable {}";

    if !source.contains(NEEDLE) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "ExpoModulesJSI JavaScriptError.swift changed; review Swift 6.4 CppError transform",
        ));
    }
    let rewritten = source.replacen(NEEDLE, REPLACEMENT, 1);
    if !rewritten.contains(DESC_MARKER) {
        return Ok(rewritten);
    }
    if !rewritten.contains(DESC_NEEDLE) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "ExpoModulesJSI JavaScriptError.swift CustomStringConvertible extension changed; review Swift 6.4 CppError transform",
        ));
    }
    Ok(rewritten.replacen(DESC_NEEDLE, DESC_REPLACEMENT, 1))
}

/// Cleans emitted `.swiftinterface` files for `ExpoModulesJSI` matching Expo's prebuild script.
#[must_use]
pub fn clean_swiftinterface(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut skipping_objc_ext = false;
    let mut pending_attr: Option<&str> = None;

    for line in source.lines() {
        if skipping_objc_ext {
            if line == "}" {
                skipping_objc_ext = false;
            }
            continue;
        }
        if line.starts_with("extension __ObjC.") || line.starts_with("extension __ObjC::") {
            pending_attr = None;
            if !(line.contains('{') && line.trim_end().ends_with('}')) {
                skipping_objc_ext = true;
            }
            continue;
        }
        if line == "@usableFromInline" || line == "@available(*, unavailable)" {
            if let Some(prev) = pending_attr.replace(line) {
                out.push_str(prev);
                out.push('\n');
            }
            continue;
        }
        if line.contains("_ConstraintThatIsNotPartOfTheAPIOfThisLibrary") {
            pending_attr = None;
            continue;
        }
        if let Some(attr) = pending_attr.take() {
            out.push_str(attr);
            out.push('\n');
        }
        out.push_str(line);
        out.push('\n');
    }
    if let Some(attr) = pending_attr {
        out.push_str(attr);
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

/// Formats SwiftPM target dependency entries, keeping raw `.product(...)`, `.target(...)`, and
/// `.byName(...)` expressions unquoted.
#[must_use]
pub fn format_swiftpm_dependency_list(deps: &[String]) -> String {
    let entries: Vec<String> = deps
        .iter()
        .map(|dep| {
            let trimmed = dep.trim();
            if trimmed.starts_with(".product(")
                || trimmed.starts_with(".target(")
                || trimmed.starts_with(".byName(")
            {
                trimmed.to_owned()
            } else {
                serde_json::to_string(dep).unwrap_or_else(|_| format!("{dep:?}"))
            }
        })
        .collect();
    format!("[{}]", entries.join(", "))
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
    render_app_package_swift_with_extensions(
        app_name,
        deployment_target,
        remote_packages,
        binary_targets,
        extra_targets,
        app_dependencies,
        app_swift_flags,
        app_linker_flags,
        &[],
    )
}

/// Renders a deterministic SwiftPM `Package.swift` manifest that also exposes one library product
/// per name in `extra_products`, each backed by the target of the same name in `extra_targets`.
///
/// `xtool` links every App Extension from its own library product, next to the app's.
#[expect(
    clippy::too_many_arguments,
    reason = "direct template rendering across SwiftPM manifest fields"
)]
#[must_use]
pub fn render_app_package_swift_with_extensions(
    app_name: &str,
    deployment_target: &str,
    remote_packages: &[String],
    binary_targets: &BTreeMap<String, String>,
    extra_targets: &[String],
    app_dependencies: &[String],
    app_swift_flags: &[String],
    app_linker_flags: &[String],
    extra_products: &[String],
) -> String {
    let products: Vec<String> = std::iter::once(app_name)
        .chain(extra_products.iter().map(String::as_str))
        .map(|name| format!(".library(name: {name:?}, targets: [{name:?}])"))
        .collect();
    let mut lines = vec![
        "// swift-tools-version: 6.0".to_owned(),
        "import PackageDescription".to_owned(),
        String::new(),
        "let package = Package(".to_owned(),
        format!("    name: {app_name:?},"),
        format!("    platforms: [.iOS({deployment_target:?})],"),
        format!("    products: [{}],", products.join(", ")),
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

    let deps_expr = format_swiftpm_dependency_list(app_dependencies);
    let swift_settings = if app_swift_flags.is_empty() {
        "[.swiftLanguageMode(.v5)]".to_owned()
    } else {
        let flags_json = serde_json::to_string(app_swift_flags).unwrap_or_else(|_| "[]".to_owned());
        format!("[.swiftLanguageMode(.v5), .unsafeFlags({flags_json})]")
    };
    lines.push("        .target(".to_owned());
    lines.push(format!("            name: {app_name:?},"));
    lines.push(format!("            dependencies: {deps_expr},"));
    if app_linker_flags.is_empty() {
        lines.push(format!("            swiftSettings: {swift_settings}"));
    } else {
        let link_json = serde_json::to_string(app_linker_flags).unwrap_or_else(|_| "[]".to_owned());
        lines.push(format!("            swiftSettings: {swift_settings},"));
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

/// One `extensions:` item of an `xtool.yml` packaging manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XtoolExtensionManifest {
    /// SwiftPM library product holding the extension, also the `.appex` and executable name.
    pub product: String,
    /// Extension bundle identifier; `xtool` derives one from the app's when absent.
    pub bundle_id: Option<String>,
    /// Extension `Info.plist` path relative to the package root.
    pub info_path: String,
    /// Files and directories copied into the root of the `.appex`.
    pub resources: Vec<String>,
    /// Extension entitlements path relative to the package root.
    pub entitlements_path: Option<String>,
}

/// Fields of an `xtool.yml` packaging manifest (schema version 1).
#[derive(Debug, Clone, Copy, Default)]
pub struct XtoolYmlManifest<'a> {
    /// App bundle identifier.
    pub bundle_id: &'a str,
    /// App library product; required by `xtool` once `Package.swift` exposes several libraries.
    pub product: Option<&'a str>,
    /// App `Info.plist` path relative to the package root.
    pub info_path: Option<&'a str>,
    /// App entitlements path relative to the package root.
    pub entitlements_path: Option<&'a str>,
    /// App icon path.
    pub icon_path: Option<&'a str>,
    /// Files and directories copied into the root of the `.app`.
    pub resources: &'a [String],
    /// App Extensions embedded into `<App>.app/PlugIns/`.
    pub extensions: &'a [XtoolExtensionManifest],
}

/// Renders an `xtool.yml` packaging manifest for `xtool dev build` / `xtool dev run`.
#[must_use]
pub fn render_xtool_yml(
    bundle_id: &str,
    info_path: Option<&str>,
    icon_path: Option<&str>,
    resources: &[String],
) -> String {
    render_xtool_yml_manifest(&XtoolYmlManifest {
        bundle_id,
        info_path,
        icon_path,
        resources,
        ..XtoolYmlManifest::default()
    })
}

/// Renders every field of an `xtool.yml` packaging manifest, omitting the absent ones.
#[must_use]
pub fn render_xtool_yml_manifest(manifest: &XtoolYmlManifest<'_>) -> String {
    let mut lines = vec![
        "version: 1".to_owned(),
        format!("bundleID: {:?}", manifest.bundle_id),
    ];
    push_yml_scalar(&mut lines, "", "product", manifest.product);
    lines.push("skipLSP: true".to_owned());
    push_yml_scalar(&mut lines, "", "infoPath", manifest.info_path);
    push_yml_scalar(
        &mut lines,
        "",
        "entitlementsPath",
        manifest.entitlements_path,
    );
    push_yml_scalar(&mut lines, "", "iconPath", manifest.icon_path);
    push_yml_list(&mut lines, "", "resources", manifest.resources);
    if !manifest.extensions.is_empty() {
        lines.push("extensions:".to_owned());
    }
    for ext in manifest.extensions {
        const INDENT: &str = "    ";
        lines.push(format!("  - product: {:?}", ext.product));
        push_yml_scalar(&mut lines, INDENT, "bundleID", ext.bundle_id.as_deref());
        push_yml_scalar(&mut lines, INDENT, "infoPath", Some(&ext.info_path));
        push_yml_scalar(
            &mut lines,
            INDENT,
            "entitlementsPath",
            ext.entitlements_path.as_deref(),
        );
        push_yml_list(&mut lines, INDENT, "resources", &ext.resources);
    }
    lines.push(String::new());
    lines.join("\n")
}

fn push_yml_scalar(lines: &mut Vec<String>, indent: &str, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        lines.push(format!("{indent}{key}: {value:?}"));
    }
}

fn push_yml_list(lines: &mut Vec<String>, indent: &str, key: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    lines.push(format!("{indent}{key}:"));
    for item in items {
        lines.push(format!("{indent}  - {item:?}"));
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn compares_outputs_in_chunks_and_requires_exact_length() {
        assert!(matches_output(io::empty(), b""));
        assert!(!matches_output(b"x".as_slice(), b""));
        let bytes = vec![42; COMPARE_BUFFER_BYTES + 1];
        assert!(matches_output(bytes.as_slice(), &bytes));

        let mut other = bytes.clone();
        assert_eq!(other.pop(), Some(42));
        assert!(!matches_output(other.as_slice(), &bytes));
        assert!(!matches_output(bytes.as_slice(), &other));
        other.push(43);
        assert!(!matches_output(other.as_slice(), &bytes));

        let mut different = io::Cursor::new(vec![0; bytes.len()]);
        assert!(!matches_output(&mut different, &bytes));
        assert_eq!(different.position(), COMPARE_BUFFER_BYTES as u64);
    }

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

    fn lookup_vfs_entry(vfs: &serde_json::Value, vpath: &str) -> Option<PathBuf> {
        let mut cur = &vfs["roots"][0];
        for part in vpath.split('/') {
            cur = cur["contents"]
                .as_array()?
                .iter()
                .find(|n| n["name"].as_str() == Some(part))?;
        }
        cur["external-contents"].as_str().map(PathBuf::from)
    }

    fn write_stub_header(root: &Path, rel: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("// {rel}\n")).unwrap();
        p
    }

    fn seed_rn81_vfs_fixture(react_xc: &Path, rn: &Path) -> Vec<(&'static str, Option<PathBuf>)> {
        let xc_bridge = write_stub_header(react_xc, "Headers/React_Core/RCTBridge.h");
        write_stub_header(
            react_xc,
            "Headers/React_RCTAppDelegate/React_RCTAppDelegate-umbrella.h",
        );
        for rel in [
            "ReactCommon/react/renderer/graphics/platform/cxx/react/renderer/graphics/Float.h",
            "ReactCommon/react/renderer/graphics/platform/android/react/renderer/graphics/AndroidOnly.h",
        ] {
            write_stub_header(rn, rel);
        }
        let rn_hdr = |rel: &str| Some(write_stub_header(rn, rel));
        vec![
            ("React/RCTBridge.h", Some(xc_bridge)),
            (
                "React/RCTNetworking.h",
                rn_hdr("Libraries/Network/RCTNetworking.h"),
            ),
            (
                "react/renderer/graphics/Float.h",
                rn_hdr(
                    "ReactCommon/react/renderer/graphics/platform/ios/react/renderer/graphics/Float.h",
                ),
            ),
            ("react/renderer/graphics/AndroidOnly.h", None),
            (
                "react/renderer/components/view/HostPlatformViewProps.h",
                rn_hdr(
                    "ReactCommon/react/renderer/components/view/platform/cxx/react/renderer/components/view/HostPlatformViewProps.h",
                ),
            ),
            (
                "ReactCommon/TurboModule.h",
                rn_hdr("ReactCommon/react/nativemodule/core/ReactCommon/TurboModule.h"),
            ),
            ("jsi/jsi.h", rn_hdr("ReactCommon/jsi/jsi/jsi.h")),
            ("yoga/YGNode.h", rn_hdr("ReactCommon/yoga/yoga/YGNode.h")),
            (
                "hermes/inspector-modern/chrome/Registration.h",
                rn_hdr("ReactCommon/hermes/inspector-modern/chrome/Registration.h"),
            ),
        ]
    }

    #[test]
    fn prepares_rn81_synthesized_vfs_header_bridge() {
        let dir = TempDir::new().unwrap();
        let react_xc = dir.path().join("React.xcframework");
        let rn = dir.path().join("node_modules/react-native");
        let expected = seed_rn81_vfs_fixture(&react_xc, &rn);

        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let bridge =
            prepare_react_header_bridge_with_rn_root(&out_root, &react_xc, Some(&rn)).unwrap();
        assert_eq!(bridge.layout, ReactHeaderLayout::SynthesizedVfs);
        assert_eq!(
            bridge.react_headers_dir,
            out_root.path().join("ReactHeadersVfs")
        );
        assert_eq!(fs::read_dir(&bridge.react_headers_dir).unwrap().count(), 0);
        let vfs: serde_json::Value =
            serde_json::from_slice(&fs::read(&bridge.vfs_yaml_path).unwrap()).unwrap();
        assert_eq!(
            vfs["roots"][0]["name"].as_str().unwrap(),
            bridge.react_headers_dir.to_string_lossy()
        );
        for (vpath, want) in expected {
            assert_eq!(lookup_vfs_entry(&vfs, vpath), want, "{vpath}");
        }
        let map = fs::read_to_string(&bridge.app_delegate_modulemap_path).unwrap();
        assert!(map.contains("React_RCTAppDelegate-umbrella.h"), "{map}");
    }

    #[test]
    fn filters_cxx_headers_and_cleans_swiftinterface() {
        assert!(is_swift_importable_objc_header(
            "#import <UIKit/UIKit.h>\n@interface Foo : NSObject\n@end\n"
        ));
        assert!(is_swift_importable_objc_header(
            "#ifdef __cplusplus\n#import <cxxreact/ReactMarker.h>\nusing namespace facebook::react::ReactMarker;\n#endif\n@interface EXAppMetricsReactMarker : NSObject\n@end\n"
        ));
        assert!(is_swift_importable_objc_header(
            "#if defined(__cplusplus)\n#include <memory>\n#else\n@import Foundation;\n#endif\n@interface Bar : NSObject\n@end\n"
        ));
        assert!(!is_swift_importable_objc_header(
            "#include <vector>\nnamespace rn {}\n"
        ));
        assert!(!is_swift_importable_objc_header(
            "#ifdef __cplusplus\n@interface Unclosed : NSObject\n@end\n"
        ));
        assert!(!is_swift_importable_objc_header(
            "#import \"RNBdReactNativeSpec/RNBdReactNativeSpec.h\"\n"
        ));
        assert!(!is_swift_importable_objc_header(
            "#import <RCTRequired/RCTRequired.h>\n"
        ));
        assert!(is_swift_importable_objc_header(
            "#if __has_include(<ReactCommon/RCTRuntimeExecutor.h>)\n@class RCTRuntimeExecutor;\n#endif\n@interface EXJavaScriptRuntimeManager : NSObject\n@end\n"
        ));
        assert!(!is_swift_importable_objc_header(
            "#if __has_include(<ReactCommon/Foo.h>)\n#import <ReactCommon/Foo.h>\n#endif\n"
        ));

        let cleaned = clean_swiftinterface(concat!(
            "public struct A {}\n",
            "extension __ObjC.Foo {\n",
            "  var x: Int\n",
            "}\n",
            "extension __ObjC::Bar {\n",
            "  var y: Int\n",
            "}\n",
            "@available(*, unavailable)\n",
            "extension __ObjC::expo.__ObjC::CppError : Swift::CustomStringConvertible {}\n",
            "public struct KeptAfterSingleLine {}\n",
            "@usableFromInline\n",
            "internal func _ConstraintThatIsNotPartOfTheAPIOfThisLibrary()\n",
            "@available(*, unavailable)\n",
            "extension Swift::Optional where Wrapped : _ConstraintThatIsNotPartOfTheAPIOfThisLibrary {}\n",
            "@available(*, unavailable)\n",
            "public func kept()\n",
            "public struct B {}\n",
        ));
        assert!(cleaned.contains("public struct A {}"));
        assert!(cleaned.contains("public struct KeptAfterSingleLine {}"));
        assert!(cleaned.contains("@available(*, unavailable)\npublic func kept()\n"));
        assert!(cleaned.contains("public struct B {}"));
        assert!(!cleaned.contains("__ObjC"));
        assert!(!cleaned.contains("_ConstraintThatIsNotPartOfTheAPIOfThisLibrary"));
    }

    #[test]
    fn transforms_expo_jsi_error_helper_and_generates_nitro_interop_header() {
        let legacy_src =
            "extension expo.CppError: Error {\n  public var message: String { \"\" }\n}\n";
        let legacy_transformed = transform_expo_jsi_java_script_error(legacy_src).unwrap();
        assert!(legacy_transformed.contains("internal var message: String"));
        assert!(!legacy_transformed.contains("_XdevCppErrorDescribable"));

        let newer_src = concat!(
            "extension expo.CppError: Error {\n",
            "  public var message: String {\n",
            "    return String(_getMessage())\n",
            "  }\n",
            "}\n",
            "extension expo.CppError: CustomStringConvertible {\n",
            "  public var description: String {\n",
            "    return message\n",
            "  }\n",
            "}\n",
        );
        let newer_transformed = transform_expo_jsi_java_script_error(newer_src).unwrap();
        assert!(newer_transformed.contains("internal var message: String"));
        assert!(!newer_transformed.contains("extension expo.CppError: CustomStringConvertible"));
        assert!(
            newer_transformed
                .contains("internal protocol _XdevCppErrorDescribable: CustomStringConvertible")
        );
        assert!(newer_transformed.contains("extension _XdevCppErrorDescribable"));
        assert!(newer_transformed.contains("extension expo.CppError: _XdevCppErrorDescribable {}"));

        let changed_desc_src = concat!(
            "extension expo.CppError: Error {\n",
            "  public var message: String { \"\" }\n",
            "}\n",
            "extension expo.CppError: CustomStringConvertible {\n",
            "  public var description: String { \"custom\" }\n",
            "}\n",
        );
        assert_eq!(
            transform_expo_jsi_java_script_error(changed_desc_src)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidManifest
        );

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

    #[test]
    fn interruption_retries_are_bounded_and_do_not_mask_other_failures() {
        let mut calls = 0;
        let result = retry_interrupted(|| {
            calls += 1;
            if calls == 1 {
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(42)
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls, 2);
        calls = 0;
        let failure = retry_interrupted::<()>(|| {
            calls += 1;
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(failure.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
        calls = 0;
        let interrupted = retry_interrupted::<()>(|| {
            calls += 1;
            Err(io::ErrorKind::Interrupted.into())
        });
        assert_eq!(interrupted.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(calls, 33);
    }

    #[cfg(unix)]
    #[test]
    fn accepts_aliased_parents_but_never_writes_through_external_links() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let alias = dir.path().join("alias");
        let private = dir.path().join("private");
        fs::create_dir(&private).unwrap();
        symlink(&private, &alias).unwrap();
        let root = SafeOutputRoot::open_or_create(&alias.join("build")).unwrap();
        let source = private.join("source");
        fs::write(&source, b"original").unwrap();
        let slot = alias.join("build/include/header.h");
        root.link_readonly(&source, &slot).unwrap();
        assert_eq!(fs::read_link(&slot).unwrap(), source);
        assert!(root.assert_contained(&slot).is_err());
        root.write_if_changed(&slot, b"generated").unwrap();
        assert_eq!(fs::read(&source).unwrap(), b"original");
        let hard = alias.join("build/hard");
        fs::hard_link(&source, &hard).unwrap();
        root.write_if_changed(&hard, b"new").unwrap();
        assert_eq!(fs::read(&source).unwrap(), b"original");
        symlink(&private, root.path().join("escape")).unwrap();
        assert!(
            root.link_readonly(&source, &alias.join("build/escape/a/b"))
                .is_err()
        );
        assert!(!private.join("a").exists());
    }

    #[test]
    fn unpublished_stages_are_exclusive_and_removed_on_drop_or_failed_publish() {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("existing");
        fs::create_dir(&dest).unwrap();
        let (first, _) = StagedFile::create(&dest).unwrap();
        let (second, _) = StagedFile::create(&dest).unwrap();
        assert_ne!(first.path(), second.path());
        let path = first.path().to_path_buf();
        drop(first);
        assert!(!path.exists());
        let path = second.path().to_path_buf();
        assert!(second.publish(&dest).is_err());
        assert!(!path.exists());
        assert!(dest.is_dir());
    }

    #[test]
    fn only_regenerable_writes_skip_the_sync_and_a_damaged_file_is_repaired() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let synced_by = |write: &dyn Fn()| {
            let before = staged_files_synced();
            write();
            staged_files_synced() - before
        };
        let durable = root.path().join("stamp");
        assert_eq!(
            synced_by(&|| drop(root.write_if_changed(&durable, b"v1").unwrap())),
            1
        );
        // Unchanged bytes are not written, so there is nothing to sync.
        assert_eq!(
            synced_by(&|| drop(root.write_if_changed(&durable, b"v1").unwrap())),
            0
        );
        assert_eq!(
            synced_by(&|| StagedFile::write(&durable, b"v2").unwrap()),
            1
        );

        let staged = root.path().join("Sources/A.swift");
        let bytes = b"import Foundation\n";
        let stage = || drop(root.write_regenerable_if_changed(&staged, bytes).unwrap());
        assert_eq!(synced_by(&stage), 0);
        // What a power loss can leave behind: no data, some of it, or unwritten blocks.
        for damage in [&b""[..], &bytes[..4], &[0; 18][..]] {
            fs::write(&staged, damage).unwrap();
            assert_eq!(synced_by(&stage), 0);
            assert_eq!(fs::read(&staged).unwrap(), bytes);
        }
        fs::remove_file(&staged).unwrap();
        stage();
        assert_eq!(fs::read(&staged).unwrap(), bytes);
    }

    #[test]
    fn header_bridge_is_staged_without_syncs_and_repaired_after_a_crash() {
        let dir = TempDir::new().unwrap();
        let react = dir.path().join("React.xcframework");
        let headers = react.join("ios-arm64/React.framework/Headers");
        fs::create_dir_all(&headers).unwrap();
        fs::write(headers.join("RCTBridge.h"), "// header\n").unwrap();
        fs::write(
            react.join("React-VFS-template.yaml"),
            "root: ${ROOT_PATH}\n",
        )
        .unwrap();
        let root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();

        let before = staged_files_synced();
        let bridge = prepare_react_header_bridge(&root, &react).unwrap();
        let staged = [
            bridge.vfs_yaml_path,
            bridge.app_delegate_modulemap_path,
            bridge.react_forwarding_dir.join("RCTBridge.h"),
        ]
        .map(|path| (fs::read(&path).unwrap(), path));
        for (_, path) in &staged {
            File::create(path).unwrap();
        }
        prepare_react_header_bridge(&root, &react).unwrap();
        for (bytes, path) in &staged {
            assert_ne!(bytes, b"");
            assert_eq!(&fs::read(path).unwrap(), bytes, "{}", path.display());
        }
        assert_eq!(staged_files_synced(), before);
    }

    #[cfg(unix)]
    #[test]
    fn write_if_changed_sets_world_readable_mode_and_preserves_exec_bit() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let asset = root.path().join("Assets.car");
        root.write_if_changed(&asset, b"car-data").unwrap();
        let mode = fs::metadata(&asset).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);

        // Warm file written under older 0o600 defaults is repaired even when bytes match.
        fs::set_permissions(&asset, fs::Permissions::from_mode(0o600)).unwrap();
        root.write_if_changed(&asset, b"car-data").unwrap();
        let repaired = fs::metadata(&asset).unwrap().permissions().mode() & 0o777;
        assert_eq!(repaired, 0o644);

        // Execute bit is preserved on cached executables/shims.
        let shim = root.path().join("tool");
        root.write_if_changed(&shim, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        root.write_if_changed(&shim, b"#!/bin/sh\n").unwrap();
        let shim_mode = fs::metadata(&shim).unwrap().permissions().mode() & 0o777;
        assert_eq!(shim_mode, 0o755);
    }

    #[test]
    fn render_app_package_swift_supports_product_expressions_and_empty_swift_flags() {
        let pkg = render_app_package_swift_with_linker_flags(
            "NitroExample",
            "16.0",
            &[
                ".package(name: \"ReactNative\", path: \"build/xcframeworks\")".to_owned(),
                ".package(name: \"NitroModules\", path: \"build/generated/autolinking/libs/NitroModules\")".to_owned(),
            ],
            &BTreeMap::new(),
            &[],
            &[
                ".product(name: \"React\", package: \"ReactNative\")".to_owned(),
                "LocalHelper".to_owned(),
                ".product(name: \"NitroModules\", package: \"NitroModules\")".to_owned(),
            ],
            &[],
            &["-Xlinker".to_owned(), "-ObjC".to_owned()],
        );
        assert!(pkg.contains(
            "dependencies: [.product(name: \"React\", package: \"ReactNative\"), \"LocalHelper\", .product(name: \"NitroModules\", package: \"NitroModules\")],"
        ));
        assert!(pkg.contains("swiftSettings: [.swiftLanguageMode(.v5)],"));
        assert!(!pkg.contains(".unsafeFlags([])"));
        assert!(pkg.contains("linkerSettings: [.unsafeFlags([\"-Xlinker\",\"-ObjC\"])]"));
    }

    #[test]
    fn open_or_create_writes_xdev_markers_and_preserves_custom_gitignore() {
        let dir = TempDir::new().unwrap();
        let build_dir = dir.path().join(".xdev/build");
        let _root = SafeOutputRoot::open_or_create(&build_dir).unwrap();

        let gitignore_path = dir.path().join(".xdev/.gitignore");
        let tag_path = dir.path().join(".xdev/CACHEDIR.TAG");
        let gitignore = fs::read_to_string(&gitignore_path).unwrap();
        assert!(gitignore.contains("\n*\n"));
        assert!(gitignore.contains("!podspecs.lock.json"));
        let tag = fs::read_to_string(&tag_path).unwrap();
        assert!(tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55"));

        // Existing custom .gitignore must never be clobbered on subsequent runs.
        fs::write(&gitignore_path, "# custom\nbuild/\n").unwrap();
        let _root_again = SafeOutputRoot::open_or_create(&build_dir).unwrap();
        assert_eq!(
            fs::read_to_string(&gitignore_path).unwrap(),
            "# custom\nbuild/\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_or_create_rejects_symlink_xdev_markers() {
        use std::os::unix::fs::symlink;

        let dir_gi = TempDir::new().unwrap();
        fs::create_dir_all(dir_gi.path().join(".xdev")).unwrap();
        let decoy = dir_gi.path().join("decoy");
        fs::write(&decoy, "secret").unwrap();
        symlink(&decoy, dir_gi.path().join(".xdev/.gitignore")).unwrap();
        let err = SafeOutputRoot::open_or_create(&dir_gi.path().join(".xdev/build")).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);

        let dir_tag = TempDir::new().unwrap();
        fs::create_dir_all(dir_tag.path().join(".xdev")).unwrap();
        let decoy_tag = dir_tag.path().join("decoy");
        fs::write(&decoy_tag, "secret").unwrap();
        symlink(&decoy_tag, dir_tag.path().join(".xdev/CACHEDIR.TAG")).unwrap();
        let err_tag =
            SafeOutputRoot::open_or_create(&dir_tag.path().join(".xdev/build")).unwrap_err();
        assert_eq!(err_tag.code(), ErrorCode::InvalidArgument);
    }

    #[test]
    fn open_or_create_writes_cachedir_tag_for_xdg_project_cache() {
        let dir = TempDir::new().unwrap();
        let cache_base = dir.path().join("cache");
        let proj_cache = cache_base.join("projects/demo-0123456789abcdef");
        let _root = SafeOutputRoot::open_or_create(&proj_cache.join("build")).unwrap();

        let base_tag = fs::read_to_string(cache_base.join("CACHEDIR.TAG")).unwrap();
        let proj_tag = fs::read_to_string(proj_cache.join("CACHEDIR.TAG")).unwrap();
        assert!(base_tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55"));
        assert!(proj_tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55"));
        assert!(!cache_base.join(".gitignore").exists());
        assert!(!proj_cache.join(".gitignore").exists());
    }

    #[test]
    fn react_forwarding_headers_supports_per_pod_react_xcframework_layout() {
        let dir = TempDir::new().unwrap();
        let fw_headers = dir
            .path()
            .join("React.xcframework/ios-arm64/React.framework/Headers");
        let core = fw_headers.join("React_Core");
        let fabric = fw_headers.join("React_RCTFabric");
        fs::create_dir_all(&core).unwrap();
        fs::create_dir_all(&fabric).unwrap();
        for (dir_path, name) in [
            (&core, "RCTBridge.h"),
            (&core, "UIView+React.h"),
            (&core, "NSDataBigString.h"),
            (&core, "Props.h"),
            (&core, "States.h"),
            (&core, "RCTComponentViewHelpers.h"),
            (&core, "React_Core-umbrella.h"),
            (&fabric, "RCTFabricComponentsPlugins.h"),
        ] {
            fs::write(dir_path.join(name), "// header\n").unwrap();
        }
        let output_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let forwarding = output_root.path().join("Headers/ReactForwarding");
        write_react_forwarding_headers(&output_root, &fw_headers, &forwarding).unwrap();

        for expected in [
            "RCTBridge.h",
            "RCTFabricComponentsPlugins.h",
            "UIView+React.h",
            "NSDataBigString.h",
        ] {
            assert_eq!(
                fs::read_to_string(forwarding.join(expected)).unwrap(),
                format!("#import <React/{expected}>\n"),
                "{expected}"
            );
        }
        for excluded in [
            "Props.h",
            "States.h",
            "RCTComponentViewHelpers.h",
            "React_Core-umbrella.h",
        ] {
            assert!(!forwarding.join(excluded).exists(), "unexpected {excluded}");
        }
    }

    #[test]
    fn render_app_package_swift_exposes_one_library_per_extension() {
        let render = |extra_products: &[String]| {
            render_app_package_swift_with_extensions(
                "Demo",
                "16.4",
                &[],
                &BTreeMap::new(),
                &[".target(name: \"Widgets\", dependencies: [])".to_owned()],
                &[],
                &[],
                &[],
                extra_products,
            )
        };
        assert!(render(&["Widgets".to_owned(), "Share".to_owned()]).contains(
            "    products: [.library(name: \"Demo\", targets: [\"Demo\"]), .library(name: \"Widgets\", targets: [\"Widgets\"]), .library(name: \"Share\", targets: [\"Share\"])],\n"
        ));
        assert!(
            render(&[])
                .contains("    products: [.library(name: \"Demo\", targets: [\"Demo\"])],\n")
        );
    }

    #[test]
    fn render_xtool_yml_keeps_the_minimal_layout_without_extensions() {
        assert_eq!(
            render_xtool_yml(
                "dev.demo.app",
                Some("Info.plist"),
                Some("/icon.png"),
                &["Resources/main.jsbundle".to_owned()],
            ),
            r#"version: 1
bundleID: "dev.demo.app"
skipLSP: true
infoPath: "Info.plist"
iconPath: "/icon.png"
resources:
  - "Resources/main.jsbundle"
"#
        );
    }

    #[test]
    fn render_xtool_yml_manifest_lists_extensions_and_entitlements() {
        let extensions = [
            XtoolExtensionManifest {
                product: "Widgets".to_owned(),
                bundle_id: Some("dev.demo.app.widgets".to_owned()),
                info_path: "Extensions/Widgets/Info.plist".to_owned(),
                resources: vec!["Resources/ExpoWidgets.bundle".to_owned()],
                entitlements_path: Some("Extensions/Widgets/Entitlements.plist".to_owned()),
            },
            XtoolExtensionManifest {
                product: "Share".to_owned(),
                info_path: "Extensions/Share/Info.plist".to_owned(),
                ..XtoolExtensionManifest::default()
            },
        ];
        let yml = render_xtool_yml_manifest(&XtoolYmlManifest {
            bundle_id: "dev.demo.app",
            product: Some("Demo"),
            info_path: Some("Info.plist"),
            entitlements_path: Some("App.entitlements"),
            extensions: &extensions,
            ..XtoolYmlManifest::default()
        });
        assert_eq!(
            yml,
            r#"version: 1
bundleID: "dev.demo.app"
product: "Demo"
skipLSP: true
infoPath: "Info.plist"
entitlementsPath: "App.entitlements"
extensions:
  - product: "Widgets"
    bundleID: "dev.demo.app.widgets"
    infoPath: "Extensions/Widgets/Info.plist"
    entitlementsPath: "Extensions/Widgets/Entitlements.plist"
    resources:
      - "Resources/ExpoWidgets.bundle"
  - product: "Share"
    infoPath: "Extensions/Share/Info.plist"
"#
        );
    }
}
