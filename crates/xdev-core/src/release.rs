//! Release `.ipa` packaging & App Store validation, LCOV coverage & test sharding,
//! shared remote binary cache models, and parked `stackflip/setup-xsim` CI workflow generation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};

use flate2::Crc;
use flate2::read::DeflateDecoder;
use plist::Value;
use sha2::{Digest, Sha256};

use crate::error::{ErrorCode, XdevError};
use crate::macho::{CPU_TYPE_ARM64, RpathAuditReport, verify_app_rpath_for_cpu};
use crate::model::{BuildConfiguration, OutputFormat};
use crate::ordered_deflate::{
    CHUNK_BYTES, CHUNK_RUNS_MAX, DeflatedChunk, DeflatedRun, RawChunk, RawRun, deflate_in_order,
    worker_count,
};
use crate::overlay::{SafeOutputRoot, StagedFile, StagingDir, retry_interrupted};

const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_CD_SIG: u32 = 0x0201_4b50;
const ZIP_LOCAL_SIG: u32 = 0x0403_4b50;
const ZIP_METHOD_STORE: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;
const ZIP_VERSION_NEEDED: u16 = 20;
const ZIP_VERSION_MADE_BY_UNIX: u16 = (3 << 8) | 0x0014;
const ZIP_DOS_DATE_FIXED: u16 = 0x5421;
const ZIP_CD_BYTES_MAX: usize = 32 * 1024 * 1024;
const ZIP_EOCD_SEARCH_MAX: usize = 65_557;
const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const IPA_PLIST_BYTES_MAX: usize = 4 * 1024 * 1024;
const WALK_DEPTH_MAX: usize = 64;
/// Maximum `LCOV` tracefile input size accepted (64 MiB).
pub const LCOV_BYTES_MAX: usize = 64 * 1024 * 1024;
const CI_SHARDS_MAX: u16 = 32;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_EMBEDDED_ENTITLEMENTS: u32 = 0xfade_7171;
const CS_INDEX_SLOTS_MAX: usize = 32;

/// Maximum `.ipa` archive file or extracted payload size (2 GiB).
pub const IPA_BYTES_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum ZIP entries allowed inside a single `.ipa` archive.
pub const IPA_ENTRIES_MAX: usize = 65_535;

/// Maximum compressed binary-cache archive size accepted by remote cache push/pull (512 MiB).
pub const REMOTE_CACHE_BYTES_MAX: u64 = 512 * 1024 * 1024;

/// Distribution target controlling signing and entitlements verification for `xdev build`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportMethod {
    /// Apple App Store / `TestFlight` distribution (requires `embedded.mobileprovision` and rejects `get-task-allow=true`).
    AppStore,
    /// Ad-Hoc enterprise/device distribution.
    AdHoc,
    /// Local development signing profile.
    Development,
}

impl ExportMethod {
    /// Parses a CLI `--export-method` string (`app-store`, `ad-hoc`, or `development`).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] with [`ErrorCode::InvalidArgument`] for unrecognized values.
    pub fn parse(raw: &str) -> Result<Self, XdevError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "app-store" => Ok(Self::AppStore),
            "ad-hoc" => Ok(Self::AdHoc),
            "development" => Ok(Self::Development),
            _ => Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "invalid --export-method '{raw}' (expected app-store, ad-hoc, or development)"
                ),
            )),
        }
    }

    /// Returns the canonical kebab-case identifier for this export method.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AppStore => "app-store",
            Self::AdHoc => "ad-hoc",
            Self::Development => "development",
        }
    }
}

/// Parsed options for `xdev build` (release `.ipa` packaging, validation, and `xtoolbox upload`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReleaseBuildOptions {
    /// Application Project root directory.
    pub project_dir: PathBuf,
    /// Target build configuration (`Debug` or `Release`).
    pub configuration: BuildConfiguration,
    /// Optional prebuilt `.app` bundle path to package into an `.ipa`.
    pub app_bundle: Option<PathBuf>,
    /// Optional output `.ipa` path.
    pub output: Option<PathBuf>,
    /// Distribution export method (`app-store`, `ad-hoc`, `development`).
    pub export_method: ExportMethod,
    /// Optional provisioning profile (`.mobileprovision`) to embed before packaging.
    pub provisioning_profile: Option<PathBuf>,
    /// Hand off the verified `.ipa` directly into `xtoolbox upload`.
    pub upload: bool,
    /// Skip post-package offline App Store `.ipa` validation gates.
    pub no_verify: bool,
    /// Validate inputs and emit plan without writing `.ipa` or invoking `xtoolbox upload`.
    pub dry_run: bool,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

/// Metadata emitted after packaging an `.app` bundle into an `.ipa` ZIP archive.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct IpaPackageReport {
    /// Final `.ipa` path on disk.
    pub ipa_path: PathBuf,
    /// App bundle directory name (for example `Harbour.app`).
    pub app_bundle_name: String,
    /// Total ZIP entries written.
    pub entries_written: usize,
    /// Total uncompressed payload bytes written.
    pub uncompressed_bytes: u64,
    /// Final `.ipa` file size on disk.
    pub archive_bytes: u64,
    /// Lowercase SHA-256 hex digest of the written `.ipa` file.
    pub sha256: String,
}

/// Offline release `.ipa` validation report returned by [`validate_release_ipa`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReleaseValidationReport {
    /// Validated `.ipa` path.
    pub ipa_path: PathBuf,
    /// Validated export method.
    pub export_method: ExportMethod,
    /// App bundle directory name inside `Payload/`.
    pub app_bundle_name: String,
    /// `CFBundleIdentifier` from `Info.plist`.
    pub bundle_identifier: String,
    /// `CFBundleVersion` from `Info.plist`.
    pub bundle_version: String,
    /// `CFBundleShortVersionString` from `Info.plist`.
    pub short_version: String,
    /// `CFBundleExecutable` from `Info.plist`.
    pub executable_name: String,
    /// `MinimumOSVersion` from `Info.plist`.
    pub minimum_os_version: String,
    /// `UIDeviceFamily` integer array from `Info.plist`.
    pub device_family: Vec<i64>,
    /// Whether `embedded.mobileprovision` was present and non-empty.
    pub has_mobileprovision: bool,
    /// Value of `get-task-allow` entitlement when discovered.
    pub get_task_allow: Option<bool>,
    /// `Mach-O` `@rpath` Link Verification Gate report.
    pub rpath_audit: RpathAuditReport,
    /// Lowercase SHA-256 hex digest of the validated `.ipa`.
    pub ipa_sha256: String,
}

#[derive(Debug, Clone)]
enum AppEntryKind {
    Dir,
    Regular(PathBuf, u32),
    Symlink(String),
}

#[derive(Debug, Clone)]
struct CollectedAppEntry {
    zip_name: String,
    kind: AppEntryKind,
}

struct ZipRecord {
    zip_name: String,
    method: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    external_attrs: u32,
    local_header_offset: u32,
}

/// A regular file whose compressed bytes are being written.
struct OpenZipEntry {
    local_pos: u64,
    local_header_offset: u32,
    crc: Crc,
    compressed: u64,
    uncompressed: u64,
    /// Whether the local header still has zeros where the CRC and sizes belong.
    header_unsized: bool,
}

/// Reads regular files in archive order into bounded chunks.
struct BundleReader<'a> {
    entries: std::slice::Iter<'a, CollectedAppEntry>,
    open: Option<OpenBundleFile<'a>>,
}

struct OpenBundleFile<'a> {
    path: &'a Path,
    file: File,
    bytes_read: u64,
}

/// Writes local entries in archive order while their compressed bytes arrive.
struct IpaWriter<'a> {
    out: BufWriter<File>,
    dest_path: &'a Path,
    entries: &'a [CollectedAppEntry],
    /// Finished entries. Its length is the index of the next entry to write.
    records: Vec<ZipRecord>,
    open: Option<OpenZipEntry>,
    uncompressed_total: u64,
}

/// Packages `app_bundle` (`<App>.app`) into a deterministic `Payload/<App>.app/...` `.ipa` ZIP archive.
///
/// Enforces path-traversal and symlink containment inside `app_bundle`, streams payloads through
/// parallel `flate2` deflate + pure-Rust `CRC32`, syncs to a sibling temp file, and atomically renames
/// into `output_ipa`. The archive bytes do not depend on the number of CPUs.
///
/// # Errors
///
/// Returns [`XdevError`] if `app_bundle` is missing or invalid, any symlink escapes `app_bundle`,
/// archive size or entry bounds are exceeded, or filesystem I/O fails.
pub fn package_app_to_ipa(
    app_bundle: &Path,
    output_ipa: &Path,
) -> Result<IpaPackageReport, XdevError> {
    let app_bundle_name = validate_app_bundle_dir(app_bundle)?;
    crate::overlay::artifact_destination(app_bundle, output_ipa)?;
    validate_output_ipa_target(output_ipa)?;
    let canonical_app =
        fs::canonicalize(app_bundle).map_err(|err| XdevError::io(app_bundle, &err))?;
    let entries = collect_app_entries(&canonical_app, &app_bundle_name)?;
    if entries.len() > IPA_ENTRIES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("app bundle exceeds {IPA_ENTRIES_MAX} ZIP entries"),
        ));
    }

    let (stage, file) = StagedFile::create(output_ipa)?;
    let (entries_written, uncompressed_bytes) =
        write_zip_entries(file, stage.path(), &entries, worker_count())?;
    let archive_bytes = fs::metadata(stage.path())
        .map_err(|err| XdevError::io(output_ipa, &err))?
        .len();
    if archive_bytes > IPA_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "compressed IPA exceeds size limit",
        ));
    }
    let sha256 = sha256_file_streaming(stage.path())?;
    stage.publish(output_ipa)?;
    Ok(IpaPackageReport {
        ipa_path: output_ipa.to_path_buf(),
        app_bundle_name,
        entries_written,
        uncompressed_bytes,
        archive_bytes,
        sha256,
    })
}

fn validate_app_bundle_dir(app_bundle: &Path) -> Result<String, XdevError> {
    if !app_bundle.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("app bundle directory not found: {}", app_bundle.display()),
        ));
    }
    let Some(name_os) = app_bundle.file_name() else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid app bundle path: {}", app_bundle.display()),
        ));
    };
    let name = name_os.to_string_lossy().into_owned();
    if !Path::new(&name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("app bundle directory must end with .app: '{name}'"),
        ));
    }
    Ok(name)
}

fn validate_output_ipa_target(output_ipa: &Path) -> Result<(), XdevError> {
    if let Ok(meta) = fs::symlink_metadata(output_ipa) {
        if meta.file_type().is_symlink() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "refusing symlink at output IPA path: {}",
                    output_ipa.display()
                ),
            ));
        }
        if meta.is_dir() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("output IPA path is a directory: {}", output_ipa.display()),
            ));
        }
    }
    Ok(())
}

fn collect_app_entries(
    canonical_app: &Path,
    app_bundle_name: &str,
) -> Result<Vec<CollectedAppEntry>, XdevError> {
    let mut entries = vec![CollectedAppEntry {
        zip_name: format!("Payload/{app_bundle_name}/"),
        kind: AppEntryKind::Dir,
    }];
    let mut stack = vec![(canonical_app.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > WALK_DEPTH_MAX {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("app bundle directory nesting exceeds {WALK_DEPTH_MAX} levels"),
            ));
        }
        let read_dir = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for item in read_dir {
            let entry = item.map_err(|err| XdevError::io(&dir, &err))?;
            collect_one_app_entry(
                canonical_app,
                app_bundle_name,
                &entry.path(),
                depth,
                &mut stack,
                &mut entries,
            )?;
        }
    }
    entries.sort_by(|a, b| a.zip_name.cmp(&b.zip_name));
    Ok(entries)
}

fn collect_one_app_entry(
    canonical_app: &Path,
    app_bundle_name: &str,
    path: &Path,
    depth: usize,
    stack: &mut Vec<(PathBuf, usize)>,
    entries: &mut Vec<CollectedAppEntry>,
) -> Result<(), XdevError> {
    let meta = fs::symlink_metadata(path).map_err(|err| XdevError::io(path, &err))?;
    let rel = path.strip_prefix(canonical_app).map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!("entry escapes app bundle root: {}", path.display()),
        )
    })?;
    let rel_str = validate_relative_bundle_path(rel)?;
    let zip_base = format!("Payload/{app_bundle_name}/{rel_str}");

    if meta.file_type().is_symlink() {
        let link_text = validate_contained_symlink(canonical_app, path)?;
        entries.push(CollectedAppEntry {
            zip_name: zip_base,
            kind: AppEntryKind::Symlink(link_text),
        });
    } else if meta.is_dir() {
        entries.push(CollectedAppEntry {
            zip_name: format!("{zip_base}/"),
            kind: AppEntryKind::Dir,
        });
        stack.push((path.to_path_buf(), depth.saturating_add(1)));
    } else if meta.is_file() {
        let mode = unix_file_mode(&meta);
        entries.push(CollectedAppEntry {
            zip_name: zip_base,
            kind: AppEntryKind::Regular(path.to_path_buf(), mode),
        });
    } else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("unsupported special file in app bundle: {}", path.display()),
        ));
    }

    if entries.len() > IPA_ENTRIES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("app bundle exceeds {IPA_ENTRIES_MAX} ZIP entries"),
        ));
    }
    Ok(())
}

fn validate_contained_symlink(canonical_app: &Path, link_path: &Path) -> Result<String, XdevError> {
    let target = fs::read_link(link_path).map_err(|err| XdevError::io(link_path, &err))?;
    if target.is_absolute() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "app bundle symlink uses absolute target ({}): {}",
                target.display(),
                link_path.display()
            ),
        ));
    }
    let resolved = fs::canonicalize(link_path).map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "app bundle contains dangling or escaping symlink: {}",
                link_path.display()
            ),
        )
    })?;
    if !resolved.starts_with(canonical_app) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "app bundle symlink escapes bundle root: {} -> {}",
                link_path.display(),
                resolved.display()
            ),
        ));
    }
    Ok(target.to_string_lossy().replace('\\', "/"))
}

fn validate_relative_bundle_path(rel: &Path) -> Result<String, XdevError> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.contains('\\') || s.contains('\0') {
                    return Err(XdevError::new(
                        ErrorCode::InvalidManifest,
                        format!("unsafe character in bundle path: {}", rel.display()),
                    ));
                }
                parts.push(s.into_owned());
            }
            _ => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unsafe path component in app bundle: {}", rel.display()),
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "empty relative path inside app bundle",
        ));
    }
    Ok(parts.join("/"))
}

#[cfg(unix)]
fn unix_file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    0o100_000 | (meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn unix_file_mode(_meta: &fs::Metadata) -> u32 {
    0o100_644
}

fn write_zip_entries(
    file: File,
    dest_path: &Path,
    entries: &[CollectedAppEntry],
    workers: NonZeroUsize,
) -> Result<(usize, u64), XdevError> {
    let mut reader = BundleReader {
        entries: entries.iter(),
        open: None,
    };
    let mut writer = IpaWriter {
        out: BufWriter::new(file),
        dest_path,
        entries,
        records: Vec::with_capacity(entries.len()),
        open: None,
        uncompressed_total: 0,
    };
    deflate_in_order(
        workers,
        || reader.next_chunk(),
        |chunk| writer.write_chunk(&chunk),
    )?;
    writer.finish()
}

impl BundleReader<'_> {
    /// Returns the next full chunk, a shorter last one, or `None` after the last file.
    fn next_chunk(&mut self) -> Result<Option<RawChunk>, XdevError> {
        let mut bytes = vec![0_u8; CHUNK_BYTES];
        let mut filled = 0_usize;
        let mut runs = Vec::new();
        while runs.len() < CHUNK_RUNS_MAX {
            let Some(space) = bytes.get_mut(filled..).filter(|space| !space.is_empty()) else {
                break;
            };
            if self.open.is_none() {
                self.open = self.open_next_file()?;
            }
            let Some(open) = &mut self.open else {
                break;
            };
            let run = open.read_run(space)?;
            filled = filled.saturating_add(run.bytes);
            if run.ends_file {
                self.open = None;
            }
            runs.push(run);
        }
        bytes.truncate(filled);
        Ok((!runs.is_empty()).then_some(RawChunk { bytes, runs }))
    }
}

impl<'a> BundleReader<'a> {
    fn open_next_file(&mut self) -> Result<Option<OpenBundleFile<'a>>, XdevError> {
        let next = self.entries.find_map(|entry| match &entry.kind {
            AppEntryKind::Regular(path, _) => Some(path.as_path()),
            AppEntryKind::Dir | AppEntryKind::Symlink(_) => None,
        });
        let Some(path) = next else {
            return Ok(None);
        };
        let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
        Ok(Some(OpenBundleFile {
            path,
            file,
            bytes_read: 0,
        }))
    }
}

impl OpenBundleFile<'_> {
    /// Fills `space` unless the file ends first.
    fn read_run(&mut self, space: &mut [u8]) -> Result<RawRun, XdevError> {
        let mut bytes = 0_usize;
        let mut ends_file = false;
        while let Some(free) = space.get_mut(bytes..).filter(|free| !free.is_empty()) {
            let read = retry_interrupted(|| self.file.read(free))
                .map_err(|err| XdevError::io(self.path, &err))?;
            if read == 0 {
                ends_file = true;
                break;
            }
            bytes = bytes.saturating_add(read);
        }
        self.bytes_read = self.bytes_read.saturating_add(bytes as u64);
        if self.bytes_read > IPA_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!(
                    "bundle file exceeds {IPA_BYTES_MAX} bytes: {}",
                    self.path.display()
                ),
            ));
        }
        Ok(RawRun { bytes, ends_file })
    }
}

impl IpaWriter<'_> {
    fn write_chunk(&mut self, chunk: &DeflatedChunk) -> Result<(), XdevError> {
        let mut rest = chunk.bytes.as_slice();
        for run in &chunk.runs {
            let (deflated, tail) = rest
                .split_at_checked(run.deflated_bytes)
                .ok_or_else(|| invalid_zip("compressed run exceeds its chunk"))?;
            rest = tail;
            self.write_run(run, deflated)?;
        }
        assert_eq!(rest.len(), 0);
        Ok(())
    }

    fn write_run(&mut self, run: &DeflatedRun, deflated: &[u8]) -> Result<(), XdevError> {
        let mut open = match self.open.take() {
            Some(open) => open,
            None => self.begin_regular_entry(run)?,
        };
        self.out
            .write_all(deflated)
            .map_err(|err| XdevError::io(self.dest_path, &err))?;
        open.crc.combine(&run.crc);
        open.compressed = open.compressed.saturating_add(run.deflated_bytes as u64);
        open.uncompressed = open.uncompressed.saturating_add(run.raw_bytes as u64);
        if run.ends_file {
            self.finish_regular_entry(&open)
        } else {
            self.open = Some(open);
            Ok(())
        }
    }

    /// Writes the local header, already complete when the whole file is in `first`.
    fn begin_regular_entry(&mut self, first: &DeflatedRun) -> Result<OpenZipEntry, XdevError> {
        self.write_unstreamed_entries()?;
        let (local_pos, local_header_offset) = self.local_header_position()?;
        let entry = self
            .entries
            .get(self.records.len())
            .ok_or_else(|| invalid_zip("compressed data has no ZIP entry"))?;
        let (crc32, compressed, uncompressed) = if first.ends_file {
            (
                first.crc.sum(),
                zip32_size(first.deflated_bytes as u64, "compressed")?,
                zip32_size(first.raw_bytes as u64, "uncompressed")?,
            )
        } else {
            (0, 0, 0)
        };
        write_local_header(
            &mut self.out,
            ZIP_METHOD_DEFLATE,
            crc32,
            compressed,
            uncompressed,
            zip_name_len(&entry.zip_name)?,
            entry.zip_name.as_bytes(),
            self.dest_path,
        )?;
        Ok(OpenZipEntry {
            local_pos,
            local_header_offset,
            crc: Crc::new(),
            compressed: 0,
            uncompressed: 0,
            header_unsized: !first.ends_file,
        })
    }

    fn finish_regular_entry(&mut self, open: &OpenZipEntry) -> Result<(), XdevError> {
        let entries = self.entries;
        let Some(CollectedAppEntry {
            zip_name,
            kind: AppEntryKind::Regular(_, mode),
        }) = entries.get(self.records.len())
        else {
            return Err(invalid_zip("compressed data has no ZIP entry"));
        };
        let record = ZipRecord {
            zip_name: zip_name.clone(),
            method: ZIP_METHOD_DEFLATE,
            crc32: open.crc.sum(),
            compressed_size: zip32_size(open.compressed, "compressed")?,
            uncompressed_size: zip32_size(open.uncompressed, "uncompressed")?,
            external_attrs: mode << 16,
            local_header_offset: open.local_header_offset,
        };
        if open.header_unsized {
            patch_local_header(&mut self.out, open.local_pos, &record, self.dest_path)?;
        }
        self.push_record(record, open.uncompressed)
    }

    /// Writes the directories and symlinks that come before the next regular file.
    fn write_unstreamed_entries(&mut self) -> Result<(), XdevError> {
        let entries = self.entries;
        while let Some(entry) = entries.get(self.records.len()) {
            if matches!(entry.kind, AppEntryKind::Regular(..)) {
                break;
            }
            let (_, offset) = self.local_header_position()?;
            let name = &entry.zip_name;
            let name_len = zip_name_len(name)?;
            let (out, bytes, dest) = (&mut self.out, name.as_bytes(), self.dest_path);
            let (record, raw_len) = if let AppEntryKind::Symlink(target) = &entry.kind {
                write_symlink_zip_entry(out, name, name_len, bytes, target, offset, dest)?
            } else {
                write_dir_zip_entry(out, name, name_len, bytes, offset, dest)?
            };
            self.push_record(record, raw_len)?;
        }
        Ok(())
    }

    fn local_header_position(&mut self) -> Result<(u64, u32), XdevError> {
        let position = self
            .out
            .stream_position()
            .map_err(|err| XdevError::io(self.dest_path, &err))?;
        let offset = u32::try_from(position).map_err(|_| {
            XdevError::new(
                ErrorCode::ManifestTooLarge,
                "IPA archive exceeds 4 GiB ZIP32 offset limit",
            )
        })?;
        Ok((position, offset))
    }

    fn push_record(&mut self, record: ZipRecord, raw_len: u64) -> Result<(), XdevError> {
        self.uncompressed_total = self.uncompressed_total.saturating_add(raw_len);
        if self.uncompressed_total > IPA_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("uncompressed IPA payload exceeds {IPA_BYTES_MAX} bytes"),
            ));
        }
        self.records.push(record);
        Ok(())
    }

    fn finish(mut self) -> Result<(usize, u64), XdevError> {
        self.write_unstreamed_entries()?;
        assert!(self.open.is_none());
        assert_eq!(self.records.len(), self.entries.len());
        finalize_zip_central_directory(&mut self.out, &self.records, self.dest_path)?;
        let file = self.out.into_inner().map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed flushing IPA writer: {err}"),
            )
        })?;
        file.sync_all()
            .map_err(|err| XdevError::io(self.dest_path, &err))?;
        Ok((self.records.len(), self.uncompressed_total))
    }
}

fn zip_name_len(zip_name: &str) -> Result<u16, XdevError> {
    u16::try_from(zip_name.len()).map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("ZIP entry name too long: {zip_name}"),
        )
    })
}

fn zip32_size(bytes: u64, label: &str) -> Result<u32, XdevError> {
    u32::try_from(bytes).map_err(|_| {
        XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("{label} entry exceeds 4 GiB"),
        )
    })
}

fn write_dir_zip_entry(
    out: &mut BufWriter<File>,
    zip_name: &str,
    name_len: u16,
    name_bytes: &[u8],
    local_header_offset: u32,
    dest_path: &Path,
) -> Result<(ZipRecord, u64), XdevError> {
    write_local_header(
        out,
        ZIP_METHOD_STORE,
        0,
        0,
        0,
        name_len,
        name_bytes,
        dest_path,
    )?;
    Ok((
        ZipRecord {
            zip_name: zip_name.to_owned(),
            method: ZIP_METHOD_STORE,
            crc32: 0,
            compressed_size: 0,
            uncompressed_size: 0,
            external_attrs: 0o040_755 << 16,
            local_header_offset,
        },
        0,
    ))
}

fn write_symlink_zip_entry(
    out: &mut BufWriter<File>,
    zip_name: &str,
    name_len: u16,
    name_bytes: &[u8],
    target: &str,
    local_header_offset: u32,
    dest_path: &Path,
) -> Result<(ZipRecord, u64), XdevError> {
    let bytes = target.as_bytes();
    let mut checksum = Crc::new();
    checksum.update(bytes);
    let crc = checksum.sum();
    let len_u32 = u32::try_from(bytes.len())
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "symlink target too large"))?;
    write_local_header(
        out,
        ZIP_METHOD_STORE,
        crc,
        len_u32,
        len_u32,
        name_len,
        name_bytes,
        dest_path,
    )?;
    out.write_all(bytes)
        .map_err(|err| XdevError::io(dest_path, &err))?;
    Ok((
        ZipRecord {
            zip_name: zip_name.to_owned(),
            method: ZIP_METHOD_STORE,
            crc32: crc,
            compressed_size: len_u32,
            uncompressed_size: len_u32,
            external_attrs: 0o120_777 << 16,
            local_header_offset,
        },
        u64::from(len_u32),
    ))
}

/// Fills in the CRC and sizes that were unknown when the local header was written.
fn patch_local_header(
    out: &mut BufWriter<File>,
    local_pos: u64,
    record: &ZipRecord,
    dest_path: &Path,
) -> Result<(), XdevError> {
    retry_interrupted(|| out.seek(SeekFrom::Start(local_pos.saturating_add(14))))
        .map_err(|err| XdevError::io(dest_path, &err))?;
    for field in [
        record.crc32,
        record.compressed_size,
        record.uncompressed_size,
    ] {
        out.write_all(&field.to_le_bytes())
            .map_err(|err| XdevError::io(dest_path, &err))?;
    }
    retry_interrupted(|| out.seek(SeekFrom::End(0)))
        .map_err(|err| XdevError::io(dest_path, &err))?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "writes fixed 30-byte ZIP local file header plus filename"
)]
fn write_local_header(
    out: &mut BufWriter<File>,
    method: u16,
    crc32: u32,
    comp_size: u32,
    uncomp_size: u32,
    name_len: u16,
    name_bytes: &[u8],
    dest_path: &Path,
) -> Result<(), XdevError> {
    let mut hdr = [0u8; 30];
    copy_le_u32(&mut hdr, 0, ZIP_LOCAL_SIG);
    copy_le_u16(&mut hdr, 4, ZIP_VERSION_NEEDED);
    copy_le_u16(&mut hdr, 6, 0);
    copy_le_u16(&mut hdr, 8, method);
    copy_le_u16(&mut hdr, 10, 0);
    copy_le_u16(&mut hdr, 12, ZIP_DOS_DATE_FIXED);
    copy_le_u32(&mut hdr, 14, crc32);
    copy_le_u32(&mut hdr, 18, comp_size);
    copy_le_u32(&mut hdr, 22, uncomp_size);
    copy_le_u16(&mut hdr, 26, name_len);
    copy_le_u16(&mut hdr, 28, 0);
    out.write_all(&hdr)
        .map_err(|err| XdevError::io(dest_path, &err))?;
    out.write_all(name_bytes)
        .map_err(|err| XdevError::io(dest_path, &err))
}

fn finalize_zip_central_directory(
    out: &mut BufWriter<File>,
    records: &[ZipRecord],
    dest_path: &Path,
) -> Result<(), XdevError> {
    let cd_pos = out
        .stream_position()
        .map_err(|err| XdevError::io(dest_path, &err))?;
    let cd_offset = u32::try_from(cd_pos).map_err(|_| {
        XdevError::new(
            ErrorCode::ManifestTooLarge,
            "IPA archive exceeds 4 GiB ZIP32 central directory offset",
        )
    })?;
    let mut cd_bytes: u64 = 0;
    for rec in records {
        let name_bytes = rec.zip_name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).unwrap_or(0);
        let mut cd = [0u8; 46];
        copy_le_u32(&mut cd, 0, ZIP_CD_SIG);
        copy_le_u16(&mut cd, 4, ZIP_VERSION_MADE_BY_UNIX);
        copy_le_u16(&mut cd, 6, ZIP_VERSION_NEEDED);
        copy_le_u16(&mut cd, 8, 0);
        copy_le_u16(&mut cd, 10, rec.method);
        copy_le_u16(&mut cd, 12, 0);
        copy_le_u16(&mut cd, 14, ZIP_DOS_DATE_FIXED);
        copy_le_u32(&mut cd, 16, rec.crc32);
        copy_le_u32(&mut cd, 20, rec.compressed_size);
        copy_le_u32(&mut cd, 24, rec.uncompressed_size);
        copy_le_u16(&mut cd, 28, name_len);
        copy_le_u16(&mut cd, 30, 0);
        copy_le_u16(&mut cd, 32, 0);
        copy_le_u16(&mut cd, 34, 0);
        copy_le_u16(&mut cd, 36, 0);
        copy_le_u32(&mut cd, 38, rec.external_attrs);
        copy_le_u32(&mut cd, 42, rec.local_header_offset);
        out.write_all(&cd)
            .map_err(|err| XdevError::io(dest_path, &err))?;
        out.write_all(name_bytes)
            .map_err(|err| XdevError::io(dest_path, &err))?;
        cd_bytes = cd_bytes
            .saturating_add(46)
            .saturating_add(u64::from(name_len));
    }

    let cd_size = u32::try_from(cd_bytes).map_err(|_| {
        XdevError::new(
            ErrorCode::ManifestTooLarge,
            "ZIP central directory exceeds 4 GiB",
        )
    })?;
    let count = u16::try_from(records.len()).map_err(|_| {
        XdevError::new(ErrorCode::ManifestTooLarge, "ZIP entry count exceeds 65535")
    })?;
    let mut eocd = [0u8; 22];
    copy_le_u32(&mut eocd, 0, ZIP_EOCD_SIG);
    copy_le_u16(&mut eocd, 4, 0);
    copy_le_u16(&mut eocd, 6, 0);
    copy_le_u16(&mut eocd, 8, count);
    copy_le_u16(&mut eocd, 10, count);
    copy_le_u32(&mut eocd, 12, cd_size);
    copy_le_u32(&mut eocd, 16, cd_offset);
    copy_le_u16(&mut eocd, 20, 0);
    out.write_all(&eocd)
        .map_err(|err| XdevError::io(dest_path, &err))
}

/// Validates a distribution `.ipa` archive offline before upload or installation.
///
/// Checks ZIP integrity and path-traversal safety, extracts `Payload/<App>.app/` into a safe
/// temporary staging directory, verifies required `Info.plist` keys (`CFBundleIdentifier`,
/// `CFBundleVersion`, `CFBundleShortVersionString`, `CFBundleExecutable`, `MinimumOSVersion`,
/// `UIDeviceFamily`), checks `embedded.mobileprovision` when `require_signed` is `true`, rejects
/// `get-task-allow=true` in [`ExportMethod::AppStore`] distribution mode, and runs
/// [`verify_app_rpath_for_cpu`] across the app executable and embedded frameworks.
///
/// # Errors
///
/// Returns [`XdevError`] when archive inspection, plist checks, signing/entitlement rules, or
/// `Mach-O` `@rpath` gates fail.
pub fn validate_release_ipa(
    ipa_path: &Path,
    export_method: ExportMethod,
    require_signed: bool,
) -> Result<ReleaseValidationReport, XdevError> {
    let (mut file, entries) = open_ipa(ipa_path)?;
    let stage = StagingDir::create(ipa_path.parent().unwrap_or_else(|| Path::new(".")))?;
    let root = SafeOutputRoot::open_or_create(stage.path())?;
    let app_bundle_name = extract_ipa_payload(&mut file, &entries, &root, ipa_path)?;
    let app_dir = root.path().join("Payload").join(&app_bundle_name);
    let ipa_sha256 = sha256_file_streaming(ipa_path)?;

    validate_staged_app_bundle(
        &app_dir,
        &app_bundle_name,
        ipa_path,
        export_method,
        require_signed,
        ipa_sha256,
    )
}

fn invalid_zip(detail: &str) -> XdevError {
    XdevError::new(ErrorCode::InvalidManifest, detail)
}

fn open_ipa(path: &Path) -> Result<(File, Vec<ParsedZipCdEntry>), XdevError> {
    if !path.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("IPA not found: {}", path.display()),
        ));
    }
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let len = file
        .metadata()
        .map_err(|err| XdevError::io(path, &err))?
        .len();
    if len > IPA_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "IPA exceeds size limit",
        ));
    }
    let (offset, size, count) = locate_zip_cd(&mut file, len, path)?;
    let mut entries = read_zip_cd_entries(&mut file, offset, size, count, path)?;
    let mut names = BTreeSet::new();
    let mut total = 0_u64;
    for entry in &mut entries {
        total = total.saturating_add(entry.uncompressed_size);
        if total > IPA_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                "IPA extracted size exceeds limit",
            ));
        }
        if !names.insert(entry.name.trim_end_matches('/').to_ascii_lowercase()) {
            return Err(invalid_zip("duplicate ZIP entry"));
        }
        entry.data_offset = validate_local_header(&mut file, entry, offset, path)?;
    }
    Ok((file, entries))
}

/// Reads only the Dev Client plist after checking the ZIP directory and local entry paths.
///
/// # Errors
///
/// Returns an error for ambiguous bundles, unsafe paths, corrupt metadata or an oversized plist.
pub fn read_ipa_info_plist(path: &Path) -> Result<(String, Vec<u8>), XdevError> {
    let (mut file, entries) = open_ipa(path)?;
    let name = single_app_name(&entries)?;
    let plist_name = format!("Payload/{name}/Info.plist");
    let entry = entries
        .iter()
        .find(|entry| entry.name == plist_name && !entry.is_symlink())
        .ok_or_else(|| invalid_zip("IPA missing Payload/<App>.app/Info.plist"))?;
    if entry.uncompressed_size > IPA_PLIST_BYTES_MAX as u64
        || entry.compressed_size > IPA_PLIST_BYTES_MAX as u64
    {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "IPA Info.plist exceeds size limit",
        ));
    }
    let mut bytes = Vec::new();
    stream_zip_entry(&mut file, entry, path, &mut bytes)?;
    Ok((name, bytes))
}

struct ParsedZipCdEntry {
    name: String,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    external_attrs: u32,
    local_header_offset: u64,
    data_offset: u64,
}

impl ParsedZipCdEntry {
    const fn is_symlink(&self) -> bool {
        ((self.external_attrs >> 16) & 0o170_000) == 0o120_000
    }
}

fn locate_zip_cd(
    file: &mut File,
    file_len: u64,
    path: &Path,
) -> Result<(u64, usize, u16), XdevError> {
    if file_len < 22 {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "file too small to be a valid IPA archive: {}",
                path.display()
            ),
        ));
    }
    let tail_len =
        usize::try_from(file_len.min(u64::try_from(ZIP_EOCD_SEARCH_MAX).unwrap_or(65_557)))
            .unwrap_or(22);
    let tail_start = file_len.saturating_sub(u64::try_from(tail_len).unwrap_or(22));
    retry_interrupted(|| file.seek(SeekFrom::Start(tail_start)))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut pos = tail.len().saturating_sub(22);
    loop {
        if read_le_u32(&tail, pos) == Some(ZIP_EOCD_SIG)
            && read_le_u16(&tail, pos + 20).map(usize::from) == Some(tail.len() - pos - 22)
        {
            let entry_count = read_le_u16(&tail, pos + 10).unwrap_or(0);
            let cd_size = usize::try_from(read_le_u32(&tail, pos + 12).unwrap_or(0)).unwrap_or(0);
            let cd_offset = u64::from(read_le_u32(&tail, pos + 16).unwrap_or(0));
            if read_le_u32(&tail, pos + 4) != Some(0)
                || read_le_u16(&tail, pos + 8) != Some(entry_count)
                || cd_size > ZIP_CD_BYTES_MAX
                || cd_offset.saturating_add(u64::try_from(cd_size).unwrap_or(u64::MAX))
                    != tail_start + pos as u64
            {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("corrupt ZIP central directory bounds in {}", path.display()),
                ));
            }
            return Ok((cd_offset, cd_size, entry_count));
        }
        if pos == 0 {
            break;
        }
        pos -= 1;
    }
    Err(XdevError::new(
        ErrorCode::InvalidManifest,
        format!(
            "ZIP End-Of-Central-Directory signature missing in {}",
            path.display()
        ),
    ))
}

fn read_zip_cd_entries(
    file: &mut File,
    cd_offset: u64,
    cd_size: usize,
    entry_count: u16,
    path: &Path,
) -> Result<Vec<ParsedZipCdEntry>, XdevError> {
    if usize::from(entry_count) > IPA_ENTRIES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("IPA exceeds {IPA_ENTRIES_MAX} entries"),
        ));
    }
    retry_interrupted(|| file.seek(SeekFrom::Start(cd_offset)))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut cd_buf = vec![0u8; cd_size];
    file.read_exact(&mut cd_buf)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut out = Vec::with_capacity(usize::from(entry_count));
    let mut cursor = 0usize;
    for _ in 0..entry_count {
        if cursor.saturating_add(46) > cd_buf.len()
            || read_le_u32(&cd_buf, cursor) != Some(ZIP_CD_SIG)
        {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("corrupt ZIP central directory record in {}", path.display()),
            ));
        }
        let method = read_le_u16(&cd_buf, cursor + 10).unwrap_or(u16::MAX);
        let crc32 = read_le_u32(&cd_buf, cursor + 16).unwrap_or(0);
        let compressed_size = u64::from(read_le_u32(&cd_buf, cursor + 20).unwrap_or(0));
        let uncompressed_size = u64::from(read_le_u32(&cd_buf, cursor + 24).unwrap_or(0));
        let name_len = usize::from(read_le_u16(&cd_buf, cursor + 28).unwrap_or(0));
        let extra_len = usize::from(read_le_u16(&cd_buf, cursor + 30).unwrap_or(0));
        let comment_len = usize::from(read_le_u16(&cd_buf, cursor + 32).unwrap_or(0));
        let external_attrs = read_le_u32(&cd_buf, cursor + 38).unwrap_or(0);
        let local_header_offset = u64::from(read_le_u32(&cd_buf, cursor + 42).unwrap_or(0));
        let name_start = cursor + 46;
        let name_end = name_start.saturating_add(name_len);
        let Some(name_bytes) = cd_buf.get(name_start..name_end) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "truncated ZIP entry filename",
            ));
        };
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| invalid_zip("invalid ZIP path encoding"))?
            .to_owned();
        validate_zip_entry_rel_name(&name)?;
        out.push(ParsedZipCdEntry {
            name,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            external_attrs,
            local_header_offset,
            data_offset: 0,
        });
        cursor = name_end
            .saturating_add(extra_len)
            .saturating_add(comment_len);
    }
    if cursor != cd_size {
        return Err(invalid_zip("ZIP directory size mismatch"));
    }
    Ok(out)
}

fn validate_zip_entry_rel_name(name: &str) -> Result<(), XdevError> {
    if name.is_empty()
        || name.contains("//")
        || name.split('/').any(|part| part == ".")
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid ZIP entry path: '{name}'"),
        ));
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("IPA contains absolute ZIP entry: '{name}'"),
        ));
    }
    for comp in path.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("IPA contains path-traversal ZIP entry: '{name}'"),
            ));
        }
    }
    Ok(())
}

fn single_app_name(entries: &[ParsedZipCdEntry]) -> Result<String, XdevError> {
    let mut app_name: Option<String> = None;
    for entry in entries {
        if let Some(rest) = entry.name.strip_prefix("Payload/")
            && let Some((top, _)) = rest.split_once('/')
            && Path::new(top)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            if let Some(existing) = &app_name {
                if existing != top {
                    return Err(XdevError::new(
                        ErrorCode::InvalidManifest,
                        format!("IPA contains multiple app bundles: {existing} and {top}"),
                    ));
                }
            } else {
                app_name = Some(top.to_owned());
            }
        }
    }
    app_name.ok_or_else(|| invalid_zip("IPA missing Payload/<App>.app directory"))
}

fn extract_ipa_payload(
    file: &mut File,
    entries: &[ParsedZipCdEntry],
    root: &SafeOutputRoot,
    ipa_path: &Path,
) -> Result<String, XdevError> {
    let app = single_app_name(entries)?;
    // Materialize links last. No archive entry may redirect subsequent writes.
    for entry in entries.iter().filter(|e| !e.is_symlink()) {
        let rel = Path::new(&entry.name);
        if entry.name.ends_with('/') {
            root.open_subdir(rel)?;
        } else {
            let dest = root.assert_contained(rel)?;
            let (stage, mut writer) = StagedFile::create(&dest)?;
            stream_zip_entry(file, entry, ipa_path, &mut writer)?;
            stage.publish(&dest)?;
        }
    }
    let app_path = root.path().join("Payload").join(&app);
    for entry in entries.iter().filter(|e| e.is_symlink()) {
        let rel = Path::new(&entry.name);
        let dest = root.assert_contained(rel)?;
        if !dest.starts_with(&app_path) || dest.exists() || entry.uncompressed_size > 4096 {
            return Err(invalid_zip("unsafe IPA symlink entry"));
        }
        let mut bytes = Vec::new();
        stream_zip_entry(file, entry, ipa_path, &mut bytes)?;
        let target =
            std::str::from_utf8(&bytes).map_err(|_| invalid_zip("invalid symlink encoding"))?;
        extract_contained_zip_symlink(root, rel, target)?;
    }
    for entry in entries.iter().filter(|e| e.is_symlink()) {
        let link = root.path().join(&entry.name);
        if !fs::canonicalize(&link).is_ok_and(|real| real.starts_with(&app_path)) {
            return Err(invalid_zip("IPA symlink escapes app or is unresolved"));
        }
    }
    Ok(app)
}

#[cfg(unix)]
fn extract_contained_zip_symlink(
    root: &SafeOutputRoot,
    rel_path: &Path,
    target_str: &str,
) -> Result<(), XdevError> {
    let target = Path::new(target_str);
    if target.is_absolute()
        || target
            .components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("IPA symlink entry uses unsafe target '{target_str}'"),
        ));
    }
    let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
    let mut depth: i32 = 0;
    for comp in parent_rel.components() {
        if matches!(comp, Component::Normal(_)) {
            depth = depth.saturating_add(1);
        }
    }
    for comp in target.components() {
        match comp {
            Component::Normal(_) => depth = depth.saturating_add(1),
            Component::ParentDir => {
                depth = depth.saturating_sub(1);
                if depth < 0 {
                    return Err(XdevError::new(
                        ErrorCode::InvalidManifest,
                        format!(
                            "IPA symlink '{}' escapes bundle root via '{target_str}'",
                            rel_path.display()
                        ),
                    ));
                }
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("IPA symlink '{}' uses unsafe component", rel_path.display()),
                ));
            }
        }
    }
    let _ = root.link_readonly(target, rel_path)?;
    Ok(())
}

#[cfg(not(unix))]
fn extract_contained_zip_symlink(
    root: &SafeOutputRoot,
    rel_path: &Path,
    target_str: &str,
) -> Result<(), XdevError> {
    root.write_if_changed(rel_path, target_str.as_bytes())?;
    Ok(())
}

fn validate_local_header(
    file: &mut File,
    entry: &ParsedZipCdEntry,
    cd_offset: u64,
    path: &Path,
) -> Result<u64, XdevError> {
    retry_interrupted(|| file.seek(SeekFrom::Start(entry.local_header_offset)))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header)
        .map_err(|err| XdevError::io(path, &err))?;
    let flags = read_le_u16(&header, 6).unwrap_or(1);
    if read_le_u32(&header, 0) != Some(ZIP_LOCAL_SIG)
        || read_le_u16(&header, 8) != Some(entry.method)
        || flags & 1 != 0
        || read_le_u16(&header, 26).map(usize::from) != Some(entry.name.len())
    {
        return Err(invalid_zip("invalid ZIP local header"));
    }
    if flags & 8 == 0
        && (read_le_u32(&header, 14) != Some(entry.crc32)
            || read_le_u32(&header, 18).map(u64::from) != Some(entry.compressed_size)
            || read_le_u32(&header, 22).map(u64::from) != Some(entry.uncompressed_size))
    {
        return Err(invalid_zip("ZIP local CRC32/size mismatch"));
    }
    let mut name = vec![0; entry.name.len()];
    file.read_exact(&mut name)
        .map_err(|err| XdevError::io(path, &err))?;
    let offset = entry.local_header_offset
        + 30
        + name.len() as u64
        + u64::from(read_le_u16(&header, 28).unwrap_or(0));
    if name != entry.name.as_bytes() || offset.saturating_add(entry.compressed_size) > cd_offset {
        return Err(invalid_zip("ZIP local path or payload bounds mismatch"));
    }
    Ok(offset)
}

fn stream_zip_entry(
    file: &mut File,
    entry: &ParsedZipCdEntry,
    path: &Path,
    writer: &mut impl Write,
) -> Result<(), XdevError> {
    retry_interrupted(|| file.seek(SeekFrom::Start(entry.data_offset)))
        .map_err(|err| XdevError::io(path, &err))?;
    let compressed = file.take(entry.compressed_size);
    let mut decoder = None;
    let mut stored;
    let reader: &mut dyn Read = match entry.method {
        ZIP_METHOD_STORE if entry.compressed_size == entry.uncompressed_size => {
            stored = compressed;
            &mut stored
        }
        ZIP_METHOD_DEFLATE => decoder.insert(DeflateDecoder::new(compressed)),
        _ => {
            return Err(invalid_zip(
                "unsupported ZIP method or stored size mismatch",
            ));
        }
    };
    let mut buf = vec![0; STREAM_BUFFER_BYTES];
    let mut crc = Crc::new();
    let mut total = 0_u64;
    loop {
        let n =
            retry_interrupted(|| reader.read(&mut buf)).map_err(|err| XdevError::io(path, &err))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > entry.uncompressed_size {
            return Err(invalid_zip("ZIP entry inflated beyond declared size"));
        }
        let chunk = buf
            .get(..n)
            .ok_or_else(|| invalid_zip("invalid ZIP read length"))?;
        crc.update(chunk);
        writer
            .write_all(chunk)
            .map_err(|err| XdevError::io(path, &err))?;
    }
    if total != entry.uncompressed_size
        || crc.sum() != entry.crc32
        || decoder.is_some_and(|d| d.total_in() != entry.compressed_size)
    {
        return Err(invalid_zip("ZIP entry CRC32/size mismatch"));
    }
    Ok(())
}

fn validate_staged_app_bundle(
    app_dir: &Path,
    app_bundle_name: &str,
    ipa_path: &Path,
    export_method: ExportMethod,
    require_signed: bool,
    ipa_sha256: String,
) -> Result<ReleaseValidationReport, XdevError> {
    let plist_path = app_dir.join("Info.plist");
    let plist_bytes = read_bounded_bytes(&plist_path, IPA_PLIST_BYTES_MAX)?;
    let parsed_plist = parse_release_info_plist(&plist_bytes, &plist_path)?;
    let exe_path = app_dir.join(&parsed_plist.executable_name);
    if !exe_path.is_file() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "CFBundleExecutable '{}' binary missing in Payload/{app_bundle_name}",
                parsed_plist.executable_name
            ),
        ));
    }

    let profile_path = app_dir.join("embedded.mobileprovision");
    let has_mobileprovision =
        profile_path.is_file() && fs::metadata(&profile_path).is_ok_and(|meta| meta.len() > 0);
    if require_signed && !has_mobileprovision {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "signed {} IPA missing Payload/{app_bundle_name}/embedded.mobileprovision",
                export_method.as_str()
            ),
        )
        .with_hint("pass --profile <path.mobileprovision> or sign with a distribution profile"));
    }

    let get_task_allow = detect_get_task_allow(app_dir, &exe_path)?;
    if export_method == ExportMethod::AppStore && get_task_allow == Some(true) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "AppStore distribution IPA must not contain get-task-allow=true",
        )
        .with_hint(
            "re-sign with an AppStore distribution profile/entitlements (get-task-allow=false)",
        ));
    }

    let cpu = (export_method == ExportMethod::AppStore).then_some(CPU_TYPE_ARM64);
    let rpath_audit = verify_app_rpath_for_cpu(app_dir, &parsed_plist.executable_name, cpu)?;
    if !rpath_audit.missing_libraries.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "release IPA Link Verification Gate failed: {}",
                rpath_audit.missing_libraries.join(", ")
            ),
        ));
    }
    if export_method == ExportMethod::AppStore
        && rpath_audit.platform.as_deref() != Some("ios_device")
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "AppStore distribution IPA requires an ios_device binary",
        ));
    }

    Ok(ReleaseValidationReport {
        ipa_path: ipa_path.to_path_buf(),
        export_method,
        app_bundle_name: app_bundle_name.to_owned(),
        bundle_identifier: parsed_plist.bundle_identifier,
        bundle_version: parsed_plist.bundle_version,
        short_version: parsed_plist.short_version,
        executable_name: parsed_plist.executable_name,
        minimum_os_version: parsed_plist.minimum_os_version,
        device_family: parsed_plist.device_family,
        has_mobileprovision,
        get_task_allow,
        rpath_audit,
        ipa_sha256,
    })
}

/// Reads the executable's filename from `<app_bundle>/Info.plist`.
///
/// # Errors
///
/// Returns [`XdevError`] when the plist is missing, invalid, or names anything but a filename.
pub fn app_executable_name(app_bundle: &Path) -> Result<String, XdevError> {
    let path = app_bundle.join("Info.plist");
    let bytes = read_bounded_bytes(&path, IPA_PLIST_BYTES_MAX)?;
    executable_name(&parse_plist_dict(&bytes, &path)?)
}

struct ParsedReleasePlist {
    bundle_identifier: String,
    bundle_version: String,
    short_version: String,
    executable_name: String,
    minimum_os_version: String,
    device_family: Vec<i64>,
}

fn parse_plist_dict(bytes: &[u8], path: &Path) -> Result<plist::Dictionary, XdevError> {
    let val = Value::from_reader(Cursor::new(bytes)).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid Info.plist at {}: {err}", path.display()),
        )
    })?;
    val.into_dictionary().ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            "Info.plist root must be a dictionary",
        )
    })
}

fn executable_name(dict: &plist::Dictionary) -> Result<String, XdevError> {
    let name = require_plist_str(dict, "CFBundleExecutable")?;
    if Path::new(&name).file_name() != Some(name.as_ref()) {
        return Err(invalid_zip("CFBundleExecutable must be a filename"));
    }
    Ok(name)
}

fn parse_release_info_plist(bytes: &[u8], path: &Path) -> Result<ParsedReleasePlist, XdevError> {
    let dict = &parse_plist_dict(bytes, path)?;

    let bundle_identifier = require_plist_str(dict, "CFBundleIdentifier")?;
    let bundle_version = require_plist_str(dict, "CFBundleVersion")?;
    let short_version = require_plist_str(dict, "CFBundleShortVersionString")?;
    let executable_name = executable_name(dict)?;
    let minimum_os_version = require_plist_str(dict, "MinimumOSVersion")?;
    let device_family = require_plist_device_family(dict)?;

    Ok(ParsedReleasePlist {
        bundle_identifier,
        bundle_version,
        short_version,
        executable_name,
        minimum_os_version,
        device_family,
    })
}

fn require_plist_str(dict: &plist::Dictionary, key: &str) -> Result<String, XdevError> {
    let Some(val) = dict
        .get(key)
        .and_then(Value::as_string)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("release Info.plist missing or empty required key '{key}'"),
        ));
    };
    Ok(val.to_owned())
}

fn require_plist_device_family(dict: &plist::Dictionary) -> Result<Vec<i64>, XdevError> {
    let Some(items) = dict.get("UIDeviceFamily").and_then(Value::as_array) else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "release Info.plist missing required key 'UIDeviceFamily'",
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(num) = item.as_signed_integer() else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "Info.plist UIDeviceFamily entries must be integers",
            ));
        };
        out.push(num);
    }
    if out.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Info.plist UIDeviceFamily must not be empty",
        ));
    }
    Ok(out)
}

fn detect_get_task_allow(app_dir: &Path, exe_path: &Path) -> Result<Option<bool>, XdevError> {
    for rel in ["archived-expanded-entitlements.xcent", "Entitlements.plist"] {
        let candidate = app_dir.join(rel);
        if candidate.is_file() {
            let bytes = read_bounded_bytes(&candidate, IPA_PLIST_BYTES_MAX)?;
            if let Some(flag) = extract_get_task_allow_from_plist(&bytes) {
                return Ok(Some(flag));
            }
        }
    }

    let mobileprovision = app_dir.join("embedded.mobileprovision");
    if mobileprovision.is_file() {
        let bytes = read_bounded_bytes(&mobileprovision, IPA_PLIST_BYTES_MAX)?;
        if let Some(flag) = extract_get_task_allow_from_mobileprovision(&bytes) {
            return Ok(Some(flag));
        }
    }

    extract_get_task_allow_from_macho_codesig(exe_path)
}

fn extract_get_task_allow_from_plist(bytes: &[u8]) -> Option<bool> {
    let val = Value::from_reader(Cursor::new(bytes)).ok()?;
    val.as_dictionary()?
        .get("get-task-allow")
        .and_then(Value::as_boolean)
}

fn extract_get_task_allow_from_mobileprovision(bytes: &[u8]) -> Option<bool> {
    let text = String::from_utf8_lossy(bytes);
    let start = text.find("<plist")?;
    let tail = text.get(start..)?;
    let end_rel = tail.find("</plist>")?;
    let xml_slice = tail.get(..end_rel.saturating_add("</plist>".len()))?;
    let val = Value::from_reader(Cursor::new(xml_slice.as_bytes())).ok()?;
    val.as_dictionary()?
        .get("Entitlements")
        .and_then(Value::as_dictionary)?
        .get("get-task-allow")
        .and_then(Value::as_boolean)
}

fn extract_get_task_allow_from_macho_codesig(exe_path: &Path) -> Result<Option<bool>, XdevError> {
    let mut file = File::open(exe_path).map_err(|err| XdevError::io(exe_path, &err))?;
    let file_len = file
        .metadata()
        .map_err(|err| XdevError::io(exe_path, &err))?
        .len();
    let Some((dataoff, datasize)) = find_codesig_range(&mut file, file_len, exe_path)? else {
        return Ok(None);
    };
    if datasize > IPA_PLIST_BYTES_MAX
        || u64::from(dataoff).saturating_add(u64::try_from(datasize).unwrap_or(u64::MAX)) > file_len
    {
        return Ok(None);
    }
    retry_interrupted(|| file.seek(SeekFrom::Start(u64::from(dataoff))))
        .map_err(|err| XdevError::io(exe_path, &err))?;
    let mut sig_buf = vec![0u8; datasize];
    file.read_exact(&mut sig_buf)
        .map_err(|err| XdevError::io(exe_path, &err))?;
    if read_be_u32(&sig_buf, 0) != Some(CSMAGIC_EMBEDDED_SIGNATURE) {
        return Ok(None);
    }
    let count = usize::try_from(read_be_u32(&sig_buf, 8).unwrap_or(0)).unwrap_or(0);
    for idx in 0..count.min(CS_INDEX_SLOTS_MAX) {
        let off = 12usize.saturating_add(idx.saturating_mul(8));
        let Some(blob_off) = read_be_u32(&sig_buf, off.saturating_add(4)) else {
            break;
        };
        let start = usize::try_from(blob_off).unwrap_or(usize::MAX);
        if read_be_u32(&sig_buf, start) == Some(CSMAGIC_EMBEDDED_ENTITLEMENTS)
            && let Some(blob_len) = read_be_u32(&sig_buf, start.saturating_add(4))
        {
            let end = start.saturating_add(usize::try_from(blob_len).unwrap_or(0));
            if let Some(xml) = sig_buf.get(start.saturating_add(8)..end)
                && let Some(flag) = extract_get_task_allow_from_plist(xml)
            {
                return Ok(Some(flag));
            }
        }
    }
    Ok(None)
}

fn find_codesig_range(
    file: &mut File,
    file_len: u64,
    exe_path: &Path,
) -> Result<Option<(u32, usize)>, XdevError> {
    if file_len < 32 {
        return Ok(None);
    }
    let mut header = [0u8; 32];
    file.read_exact(&mut header)
        .map_err(|err| XdevError::io(exe_path, &err))?;
    if read_le_u32(&header, 0) != Some(0xfeed_facf) {
        return Ok(None);
    }
    let ncmds = usize::try_from(read_le_u32(&header, 16).unwrap_or(0)).unwrap_or(0);
    let sizeofcmds = usize::try_from(read_le_u32(&header, 20).unwrap_or(0)).unwrap_or(0);
    if sizeofcmds > IPA_PLIST_BYTES_MAX
        || 32u64.saturating_add(u64::try_from(sizeofcmds).unwrap_or(u64::MAX)) > file_len
    {
        return Ok(None);
    }
    let mut cmds = vec![0u8; sizeofcmds];
    file.read_exact(&mut cmds)
        .map_err(|err| XdevError::io(exe_path, &err))?;
    let mut cursor = 0usize;
    for _ in 0..ncmds {
        let Some(cmd) = read_le_u32(&cmds, cursor) else {
            break;
        };
        let Some(cmdsize) = read_le_u32(&cmds, cursor + 4).and_then(|v| usize::try_from(v).ok())
        else {
            break;
        };
        if cmdsize < 8 || cursor.saturating_add(cmdsize) > cmds.len() {
            break;
        }
        if cmd == 0x1d && cmdsize >= 16 {
            let dataoff = read_le_u32(&cmds, cursor + 8).unwrap_or(0);
            let datasize =
                usize::try_from(read_le_u32(&cmds, cursor + 12).unwrap_or(0)).unwrap_or(0);
            return Ok(Some((dataoff, datasize)));
        }
        cursor = cursor.saturating_add(cmdsize);
    }
    Ok(None)
}

fn read_bounded_bytes(path: &Path, max_bytes: usize) -> Result<Vec<u8>, XdevError> {
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let meta = file.metadata().map_err(|err| XdevError::io(path, &err))?;
    if meta.len() > u64::try_from(max_bytes).unwrap_or(u64::MAX) {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("file exceeds {max_bytes} bytes: {}", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    file.take(
        u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1),
    )
    .read_to_end(&mut bytes)
    .map_err(|err| XdevError::io(path, &err))?;
    if bytes.len() > max_bytes {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "file exceeded {max_bytes} bytes while reading: {}",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

/// Computes the lowercase hex `SHA-256` digest of `path` using a bounded streaming buffer.
///
/// # Errors
///
/// Returns [`XdevError`] if opening or reading `path` fails.
pub fn sha256_file_streaming(path: &Path) -> Result<String, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES].into_boxed_slice();
    loop {
        let read =
            retry_interrupted(|| file.read(&mut buf)).map_err(|err| XdevError::io(path, &err))?;
        if read == 0 {
            break;
        }
        if let Some(chunk) = buf.get(..read) {
            hasher.update(chunk);
        }
    }
    Ok(hex_lower(&hasher.finalize()))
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

fn read_le_u16(buf: &[u8], off: usize) -> Option<u16> {
    let b: [u8; 2] = buf.get(off..off.saturating_add(2))?.try_into().ok()?;
    Some(u16::from_le_bytes(b))
}

fn read_le_u32(buf: &[u8], off: usize) -> Option<u32> {
    let b: [u8; 4] = buf.get(off..off.saturating_add(4))?.try_into().ok()?;
    Some(u32::from_le_bytes(b))
}

fn read_be_u32(buf: &[u8], off: usize) -> Option<u32> {
    let b: [u8; 4] = buf.get(off..off.saturating_add(4))?.try_into().ok()?;
    Some(u32::from_be_bytes(b))
}

fn copy_le_u16(buf: &mut [u8], off: usize, val: u16) {
    if let Some(slot) = buf.get_mut(off..off.saturating_add(2)) {
        slot.copy_from_slice(&val.to_le_bytes());
    }
}

fn copy_le_u32(buf: &mut [u8], off: usize, val: u32) {
    if let Some(slot) = buf.get_mut(off..off.saturating_add(4)) {
        slot.copy_from_slice(&val.to_le_bytes());
    }
}

/// Function coverage entry inside an [`LcovRecord`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LcovFunctionCoverage {
    /// Function start line number (`FN:<line>,<name>`).
    pub start_line: u32,
    /// Cumulative execution count (`FNDA:<hits>,<name>`).
    pub hits: u64,
}

/// Canonical identifier for one branch entry inside an [`LcovRecord`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct LcovBranchKey {
    /// Source line number.
    pub line: u32,
    /// Basic block identifier.
    pub block: u32,
    /// Branch identifier inside the block.
    pub branch: String,
}

/// Parsed `LCOV` coverage record for a single source file (`SF:...` .. `end_of_record`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LcovRecord {
    /// Source file path (`SF:` directive).
    pub source_file: String,
    /// Associated test names (`TN:` directives).
    pub test_names: BTreeSet<String>,
    /// Function coverage keyed by function symbol name.
    pub functions: BTreeMap<String, LcovFunctionCoverage>,
    /// Line execution hit counts keyed by 1-based line number.
    pub lines: BTreeMap<u32, u64>,
    /// Branch execution counts (`None` corresponds to `-`, never executed).
    pub branches: BTreeMap<LcovBranchKey, Option<u64>>,
}

/// Aggregate code coverage summary across one or more [`LcovRecord`] entries.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CoverageSummary {
    /// Distinct source files covered.
    pub files: usize,
    /// Total instrumented lines (`LF`).
    pub lines_found: u64,
    /// Total executed lines (`LH`).
    pub lines_hit: u64,
    /// Total instrumented functions (`FNF`).
    pub functions_found: u64,
    /// Total executed functions (`FNH`).
    pub functions_hit: u64,
    /// Total instrumented branches (`BRF`).
    pub branches_found: u64,
    /// Total executed branches (`BRH`).
    pub branches_hit: u64,
    /// Line coverage percentage in basis points (`0..=10_000`).
    pub line_coverage_bps: u32,
    /// Line coverage percentage (`0.0..=100.0`).
    pub line_coverage_pct: f64,
}

/// Parses an `LCOV` tracefile string into deterministic [`LcovRecord`] entries.
///
/// Repeated `SF:` sections for the same source file are merged automatically.
///
/// # Errors
///
/// Returns [`XdevError`] when input exceeds [`LCOV_BYTES_MAX`], a directive is malformed, or a
/// section lacks `end_of_record`.
pub fn parse_lcov(raw: &str) -> Result<Vec<LcovRecord>, XdevError> {
    if raw.len() > LCOV_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("LCOV report exceeds {LCOV_BYTES_MAX} bytes"),
        ));
    }
    let mut records: BTreeMap<String, LcovRecord> = BTreeMap::new();
    let mut current: Option<LcovRecord> = None;
    let mut pending_test_names: BTreeSet<String> = BTreeSet::new();

    for (line_idx, raw_line) in raw.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = line_idx.saturating_add(1);
        parse_lcov_line(
            line,
            line_no,
            &mut pending_test_names,
            &mut current,
            &mut records,
        )?;
    }
    if current.is_some() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "unterminated LCOV record missing `end_of_record`",
        ));
    }
    Ok(records.into_values().collect())
}

fn parse_lcov_line(
    line: &str,
    line_no: usize,
    pending_test_names: &mut BTreeSet<String>,
    current: &mut Option<LcovRecord>,
    records: &mut BTreeMap<String, LcovRecord>,
) -> Result<(), XdevError> {
    if let Some(tn) = line.strip_prefix("TN:") {
        let trimmed = tn.trim();
        if !trimmed.is_empty() {
            if let Some(rec) = current {
                rec.test_names.insert(trimmed.to_owned());
            } else {
                pending_test_names.insert(trimmed.to_owned());
            }
        }
        return Ok(());
    }
    if let Some(sf) = line.strip_prefix("SF:") {
        return begin_lcov_record(sf, line_no, pending_test_names, current);
    }
    if line == "end_of_record" {
        let Some(rec) = current.take() else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("unexpected LCOV end_of_record at line {line_no}"),
            ));
        };
        insert_or_merge_lcov_record(records, &rec);
        return Ok(());
    }
    let Some(rec) = current.as_mut() else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("LCOV directive outside SF record at line {line_no}: '{line}'"),
        ));
    };
    apply_lcov_directive(rec, line, line_no)
}

fn begin_lcov_record(
    sf: &str,
    line_no: usize,
    pending_test_names: &mut BTreeSet<String>,
    current: &mut Option<LcovRecord>,
) -> Result<(), XdevError> {
    if current.is_some() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("nested LCOV SF directive without end_of_record at line {line_no}"),
        ));
    }
    let source = sf.trim();
    if source.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("empty LCOV SF path at line {line_no}"),
        ));
    }
    let test_names = std::mem::take(pending_test_names);
    *current = Some(LcovRecord {
        source_file: source.to_owned(),
        test_names,
        functions: BTreeMap::new(),
        lines: BTreeMap::new(),
        branches: BTreeMap::new(),
    });
    Ok(())
}

fn apply_lcov_directive(rec: &mut LcovRecord, line: &str, line_no: usize) -> Result<(), XdevError> {
    if let Some(rest) = line.strip_prefix("DA:") {
        let mut parts = rest.split(',');
        let lno = parse_lcov_u32(parts.next(), line_no, "DA line")?;
        let hits = parse_lcov_u64(parts.next(), line_no, "DA hits")?;
        let entry = rec.lines.entry(lno).or_insert(0);
        *entry = entry.saturating_add(hits);
    } else if let Some(rest) = line.strip_prefix("FN:") {
        let Some((lno_raw, name_raw)) = rest.split_once(',') else {
            return Err(lcov_err(line_no, "malformed FN directive"));
        };
        let start_line = parse_lcov_u32(Some(lno_raw), line_no, "FN line")?;
        let name = name_raw.trim();
        if name.is_empty() {
            return Err(lcov_err(line_no, "empty FN function name"));
        }
        rec.functions
            .entry(name.to_owned())
            .or_insert(LcovFunctionCoverage {
                start_line,
                hits: 0,
            });
    } else if let Some(rest) = line.strip_prefix("FNDA:") {
        let Some((hits_raw, name_raw)) = rest.split_once(',') else {
            return Err(lcov_err(line_no, "malformed FNDA directive"));
        };
        let hits = parse_lcov_u64(Some(hits_raw), line_no, "FNDA hits")?;
        let name = name_raw.trim();
        let fn_entry = rec
            .functions
            .entry(name.to_owned())
            .or_insert(LcovFunctionCoverage {
                start_line: 0,
                hits: 0,
            });
        fn_entry.hits = fn_entry.hits.saturating_add(hits);
    } else if let Some(rest) = line.strip_prefix("BRDA:") {
        parse_lcov_brda(rec, rest, line_no)?;
    } else if line.starts_with("LF:")
        || line.starts_with("LH:")
        || line.starts_with("FNF:")
        || line.starts_with("FNH:")
        || line.starts_with("BRF:")
        || line.starts_with("BRH:")
    {
        // Summary counters are recomputed canonically on emit/summarize.
    } else {
        return Err(lcov_err(
            line_no,
            &format!("unsupported LCOV directive '{line}'"),
        ));
    }
    Ok(())
}

fn parse_lcov_brda(rec: &mut LcovRecord, rest: &str, line_no: usize) -> Result<(), XdevError> {
    let mut parts = rest.split(',');
    let line = parse_lcov_u32(parts.next(), line_no, "BRDA line")?;
    let block = parse_lcov_u32(parts.next(), line_no, "BRDA block")?;
    let branch = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| lcov_err(line_no, "missing BRDA branch id"))?
        .to_owned();
    let taken_raw = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| lcov_err(line_no, "missing BRDA hit count"))?;
    let taken = if taken_raw == "-" {
        None
    } else {
        Some(parse_lcov_u64(Some(taken_raw), line_no, "BRDA hits")?)
    };
    let key = LcovBranchKey {
        line,
        block,
        branch,
    };
    let merged = merge_branch_hits(rec.branches.get(&key).copied().flatten(), taken);
    rec.branches.insert(key, merged);
    Ok(())
}

fn parse_lcov_u32(raw: Option<&str>, line_no: usize, label: &str) -> Result<u32, XdevError> {
    raw.map(str::trim)
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| lcov_err(line_no, &format!("invalid {label}")))
}

fn parse_lcov_u64(raw: Option<&str>, line_no: usize, label: &str) -> Result<u64, XdevError> {
    raw.map(str::trim)
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| lcov_err(line_no, &format!("invalid {label}")))
}

fn lcov_err(line_no: usize, detail: &str) -> XdevError {
    XdevError::new(
        ErrorCode::InvalidManifest,
        format!("LCOV parse error on line {line_no}: {detail}"),
    )
}

const fn merge_branch_hits(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn insert_or_merge_lcov_record(map: &mut BTreeMap<String, LcovRecord>, incoming: &LcovRecord) {
    let target = map
        .entry(incoming.source_file.clone())
        .or_insert_with(|| LcovRecord {
            source_file: incoming.source_file.clone(),
            test_names: BTreeSet::new(),
            functions: BTreeMap::new(),
            lines: BTreeMap::new(),
            branches: BTreeMap::new(),
        });
    for tn in &incoming.test_names {
        target.test_names.insert(tn.clone());
    }
    for (name, f) in &incoming.functions {
        let entry = target
            .functions
            .entry(name.clone())
            .or_insert(LcovFunctionCoverage {
                start_line: f.start_line,
                hits: 0,
            });
        if entry.start_line == 0 && f.start_line > 0 {
            entry.start_line = f.start_line;
        }
        entry.hits = entry.hits.saturating_add(f.hits);
    }
    for (&line, &hits) in &incoming.lines {
        let entry = target.lines.entry(line).or_insert(0);
        *entry = entry.saturating_add(hits);
    }
    for (key, &hits) in &incoming.branches {
        let prev = target.branches.get(key).copied().flatten();
        target
            .branches
            .insert(key.clone(), merge_branch_hits(prev, hits));
    }
}

/// Merges multiple sharded `LCOV` record slices into a single canonical sorted record list.
#[must_use]
pub fn merge_lcov_reports(shards: &[Vec<LcovRecord>]) -> Vec<LcovRecord> {
    let mut merged = BTreeMap::new();
    for shard in shards {
        for rec in shard {
            insert_or_merge_lcov_record(&mut merged, rec);
        }
    }
    merged.into_values().collect()
}

fn push_fmt(out: &mut String, args: fmt::Arguments<'_>) {
    if fmt::write(out, args).is_err() {}
}

/// Emits canonical deterministic `LCOV` tracefile text for `records`.
#[must_use]
pub fn emit_lcov(records: &[LcovRecord]) -> String {
    let mut out = String::new();
    let mut sorted = BTreeMap::new();
    for rec in records {
        insert_or_merge_lcov_record(&mut sorted, rec);
    }
    for rec in sorted.values() {
        for tn in &rec.test_names {
            push_fmt(&mut out, format_args!("TN:{tn}\n"));
        }
        push_fmt(&mut out, format_args!("SF:{}\n", rec.source_file));
        for (name, func) in &rec.functions {
            push_fmt(&mut out, format_args!("FN:{},{name}\n", func.start_line));
        }
        for (name, func) in &rec.functions {
            push_fmt(&mut out, format_args!("FNDA:{},{name}\n", func.hits));
        }
        let fn_found = rec.functions.len();
        let fn_hit = rec.functions.values().filter(|f| f.hits > 0).count();
        if fn_found > 0 {
            push_fmt(&mut out, format_args!("FNF:{fn_found}\n"));
            push_fmt(&mut out, format_args!("FNH:{fn_hit}\n"));
        }
        emit_lcov_branches_and_lines(&mut out, rec);
        out.push_str("end_of_record\n");
    }
    out
}

fn emit_lcov_branches_and_lines(out: &mut String, rec: &LcovRecord) {
    for (key, hits) in &rec.branches {
        match hits {
            Some(n) => {
                push_fmt(
                    out,
                    format_args!("BRDA:{},{},{},{n}\n", key.line, key.block, key.branch),
                );
            }
            None => {
                push_fmt(
                    out,
                    format_args!("BRDA:{},{},{},-\n", key.line, key.block, key.branch),
                );
            }
        }
    }
    if !rec.branches.is_empty() {
        let br_found = rec.branches.len();
        let br_hit = rec
            .branches
            .values()
            .filter(|h| matches!(h, Some(n) if *n > 0))
            .count();
        push_fmt(out, format_args!("BRF:{br_found}\n"));
        push_fmt(out, format_args!("BRH:{br_hit}\n"));
    }
    for (line, hits) in &rec.lines {
        push_fmt(out, format_args!("DA:{line},{hits}\n"));
    }
    let lines_found = rec.lines.len();
    let lines_hit = rec.lines.values().filter(|&&h| h > 0).count();
    push_fmt(out, format_args!("LF:{lines_found}\n"));
    push_fmt(out, format_args!("LH:{lines_hit}\n"));
}

/// Computes aggregate line, function, and branch coverage metrics for `records`.
#[must_use]
pub fn summarize_lcov(records: &[LcovRecord]) -> CoverageSummary {
    let mut merged = BTreeMap::new();
    for rec in records {
        insert_or_merge_lcov_record(&mut merged, rec);
    }
    let mut lines_found: u64 = 0;
    let mut lines_hit: u64 = 0;
    let mut functions_found: u64 = 0;
    let mut functions_hit: u64 = 0;
    let mut branches_found: u64 = 0;
    let mut branches_hit: u64 = 0;
    for rec in merged.values() {
        lines_found =
            lines_found.saturating_add(u64::try_from(rec.lines.len()).unwrap_or(u64::MAX));
        lines_hit = lines_hit.saturating_add(
            u64::try_from(rec.lines.values().filter(|&&h| h > 0).count()).unwrap_or(u64::MAX),
        );
        functions_found =
            functions_found.saturating_add(u64::try_from(rec.functions.len()).unwrap_or(u64::MAX));
        functions_hit = functions_hit.saturating_add(
            u64::try_from(rec.functions.values().filter(|f| f.hits > 0).count())
                .unwrap_or(u64::MAX),
        );
        branches_found =
            branches_found.saturating_add(u64::try_from(rec.branches.len()).unwrap_or(u64::MAX));
        branches_hit = branches_hit.saturating_add(
            u64::try_from(
                rec.branches
                    .values()
                    .filter(|h| matches!(h, Some(n) if *n > 0))
                    .count(),
            )
            .unwrap_or(u64::MAX),
        );
    }
    let line_coverage_bps = lines_hit
        .saturating_mul(10_000)
        .checked_div(lines_found)
        .map_or(0, |scaled| {
            u32::try_from(scaled.min(10_000)).unwrap_or(10_000)
        });
    let line_coverage_pct = f64::from(line_coverage_bps) / 100.0;
    CoverageSummary {
        files: merged.len(),
        lines_found,
        lines_hit,
        functions_found,
        functions_hit,
        branches_found,
        branches_hit,
        line_coverage_bps,
        line_coverage_pct,
    }
}

/// Validates that `summary.line_coverage_pct` meets `min_pct` (`--min-coverage`).
///
/// # Errors
///
/// Returns [`XdevError`] when `min_pct` is outside `0.0..=100.0` or coverage falls below threshold.
pub fn enforce_min_coverage(summary: &CoverageSummary, min_pct: f64) -> Result<(), XdevError> {
    if !min_pct.is_finite() || !(0.0..=100.0).contains(&min_pct) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("--min-coverage must be in 0..=100, got {min_pct}"),
        ));
    }
    if summary.line_coverage_pct + 1e-9 < min_pct {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "code coverage {:.2}% is below --min-coverage {min_pct:.2}% ({}/{} lines)",
                summary.line_coverage_pct, summary.lines_hit, summary.lines_found
            ),
        ));
    }
    Ok(())
}

/// Strategy used to partition `XCTest` / `XCUITest` cases across a multi-device or simulator pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShardStrategy {
    /// Deterministic lexicographical round-robin assignment across devices.
    RoundRobin,
    /// Greedy longest-processing-time-first balancing by estimated test duration.
    DurationBalanced,
}

/// One test case entry scheduled into [`plan_test_shards`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestCaseSpec {
    /// Unique test identifier (for example `LoginTests/testBiometricFlow`).
    pub id: String,
    /// Historical or estimated test duration in milliseconds.
    pub estimated_duration_ms: u64,
}

/// One deterministic shard assigned to a specific device or simulator in a pool.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestShard {
    /// Zero-based shard index (`0..total_shards`).
    pub shard_index: usize,
    /// Total number of shards in the pool.
    pub total_shards: usize,
    /// Target device or simulator identifier (`UDID` or name).
    pub device_id: String,
    /// Disjoint ordered test cases assigned to this shard.
    pub tests: Vec<TestCaseSpec>,
    /// Cumulative estimated duration in milliseconds for this shard.
    pub estimated_duration_ms: u64,
}

/// Plans a deterministic, disjoint, complete partition of `tests` across `devices`.
///
/// # Errors
///
/// Returns [`XdevError`] when `devices` is empty, `devices` contains duplicates, or `tests`
/// contains empty or duplicate test identifiers.
pub fn plan_test_shards(
    devices: &[String],
    tests: &[TestCaseSpec],
    strategy: ShardStrategy,
) -> Result<Vec<TestShard>, XdevError> {
    if devices.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "at least one target device is required for test sharding",
        ));
    }
    let mut seen_devices = BTreeSet::new();
    for dev in devices {
        let trimmed = dev.trim();
        if trimmed.is_empty() || !seen_devices.insert(trimmed.to_owned()) {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("invalid or duplicate shard device identifier: '{dev}'"),
            ));
        }
    }
    let mut seen_tests = BTreeSet::new();
    for test in tests {
        if test.id.trim().is_empty() || !seen_tests.insert(test.id.clone()) {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("invalid or duplicate test case identifier: '{}'", test.id),
            ));
        }
    }

    let mut shards: Vec<TestShard> = devices
        .iter()
        .enumerate()
        .map(|(idx, dev)| TestShard {
            shard_index: idx,
            total_shards: devices.len(),
            device_id: dev.trim().to_owned(),
            tests: Vec::new(),
            estimated_duration_ms: 0,
        })
        .collect();

    assign_tests_to_shards(&mut shards, tests, strategy);
    assert_complete_disjoint_shards(&shards, &seen_tests);
    Ok(shards)
}

fn assign_tests_to_shards(
    shards: &mut [TestShard],
    tests: &[TestCaseSpec],
    strategy: ShardStrategy,
) {
    let mut ordered = tests.to_vec();
    match strategy {
        ShardStrategy::RoundRobin => {
            ordered.sort_by(|a, b| a.id.cmp(&b.id));
            for (idx, test) in ordered.into_iter().enumerate() {
                let slot = idx % shards.len();
                if let Some(shard) = shards.get_mut(slot) {
                    shard.estimated_duration_ms = shard
                        .estimated_duration_ms
                        .saturating_add(test.estimated_duration_ms);
                    shard.tests.push(test);
                }
            }
        }
        ShardStrategy::DurationBalanced => {
            ordered.sort_by(|a, b| {
                b.estimated_duration_ms
                    .cmp(&a.estimated_duration_ms)
                    .then_with(|| a.id.cmp(&b.id))
            });
            for test in ordered {
                if let Some((slot, _)) = shards
                    .iter()
                    .enumerate()
                    .min_by_key(|(idx, s)| (s.estimated_duration_ms, *idx))
                    && let Some(shard) = shards.get_mut(slot)
                {
                    shard.estimated_duration_ms = shard
                        .estimated_duration_ms
                        .saturating_add(test.estimated_duration_ms);
                    shard.tests.push(test);
                }
            }
            for shard in shards.iter_mut() {
                shard.tests.sort_by(|a, b| a.id.cmp(&b.id));
            }
        }
    }
}

fn assert_complete_disjoint_shards(shards: &[TestShard], expected: &BTreeSet<String>) {
    let mut assigned = BTreeSet::new();
    let mut count: usize = 0;
    for shard in shards {
        for test in &shard.tests {
            let unique = assigned.insert(test.id.clone());
            assert!(unique);
            count = count.saturating_add(1);
        }
    }
    assert_eq!(count, expected.len());
    assert_eq!(assigned, *expected);
}

/// Redacted wrapper around `XDEV_REMOTE_CACHE_TOKEN` preventing accidental secret leakage.
///
/// Both [`fmt::Debug`] and [`fmt::Display`] always print `"[REDACTED]"`, and serialization is
/// intentionally unimplemented so tokens can never enter `--json` output or cache manifests.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedCacheToken(String);

impl RedactedCacheToken {
    /// Constructs a [`RedactedCacheToken`] from a non-empty secret token string.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if the provided token is empty or whitespace-only.
    pub fn new(raw: impl Into<String>) -> Result<Self, XdevError> {
        let token = raw.into();
        let trimmed = token.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "remote cache token must be non-empty printable ASCII",
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Exposes the raw bearer token solely at the outbound HTTP authorization header boundary.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedactedCacheToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for RedactedCacheToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Configuration for the optional shared remote `SwiftPM` / `XCFramework` binary cache.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteCacheConfig {
    /// Optional base URL (`https://...` or loopback `http://127.0.0.1:...` for local testing).
    pub base_url: Option<String>,
    /// Optional redacted authentication bearer token (`XDEV_REMOTE_CACHE_TOKEN`).
    pub token: Option<RedactedCacheToken>,
    /// When `true`, skip all remote HTTP operations cleanly (`--offline` or `XDEV_OFFLINE`).
    pub offline: bool,
    /// Maximum compressed archive size accepted (capped at [`REMOTE_CACHE_BYTES_MAX`]).
    pub max_entry_bytes: u64,
}

impl fmt::Debug for RemoteCacheConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteCacheConfig")
            .field("configured", &self.base_url.is_some())
            .field("token", &self.token)
            .field("offline", &self.offline)
            .field("max_entry_bytes", &self.max_entry_bytes)
            .finish()
    }
}

fn is_loopback_authority(authority: &str) -> bool {
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|host| {
        authority.strip_prefix(host).is_some_and(|suffix| {
            suffix.is_empty()
                || suffix.strip_prefix(':').is_some_and(|port| {
                    port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
                })
        })
    })
}

impl Default for RemoteCacheConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            token: None,
            offline: false,
            max_entry_bytes: REMOTE_CACHE_BYTES_MAX,
        }
    }
}

impl RemoteCacheConfig {
    /// Validates base URL scheme, loopback-only plaintext constraints, and size caps.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when the configured URL is unsafe or size limit exceeds [`REMOTE_CACHE_BYTES_MAX`].
    pub fn validate(&self) -> Result<(), XdevError> {
        if self.max_entry_bytes == 0 || self.max_entry_bytes > REMOTE_CACHE_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("remote cache max_entry_bytes must be within 1..={REMOTE_CACHE_BYTES_MAX}"),
            ));
        }
        if let Some(raw_url) = &self.base_url {
            let trimmed = raw_url.trim();
            if trimmed.is_empty() {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "remote cache URL must not be empty",
                ));
            }
            if trimmed.contains(['@', '?', '#', '\\'])
                || raw_url.chars().any(|c| c.is_control() || c.is_whitespace())
                || self
                    .token
                    .as_ref()
                    .is_some_and(|token| trimmed.contains(token.expose_secret()))
            {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "remote cache URL must not embed credentials, queries or fragments",
                ));
            }
            let (scheme, rest) = trimmed.split_once("://").unwrap_or_default();
            let authority = rest.split('/').next().unwrap_or_default();
            let is_https = scheme == "https" && !authority.is_empty();
            let is_loopback_http = scheme == "http" && is_loopback_authority(authority);
            if !is_https && !is_loopback_http {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "remote cache URL must use https:// (or loopback http://127.0.0.1 / localhost)",
                ));
            }
        }
        Ok(())
    }
}

/// Content-addressed remote binary cache key (`v1/<triple>/<swift>/<fingerprint>.tar.gz`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteCacheKey {
    /// Target triple (for example `arm64-apple-ios`).
    pub triple: String,
    /// `Swift` toolchain version token (for example `6.2.0`).
    pub swift_version: String,
    /// Native Fingerprint hex digest or deterministic build key.
    pub fingerprint: String,
}

impl RemoteCacheKey {
    /// Validates every key component against path-traversal or delimiter injection.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when any key segment contains unsafe characters or is empty.
    pub fn validate(&self) -> Result<(), XdevError> {
        for (label, val) in [
            ("triple", self.triple.as_str()),
            ("swift_version", self.swift_version.as_str()),
            ("fingerprint", self.fingerprint.as_str()),
        ] {
            let valid = !val.is_empty()
                && !val.starts_with('.')
                && !val.contains("..")
                && val
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if !valid {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid remote cache key {label}: '{val}'"),
                ));
            }
        }
        Ok(())
    }

    /// Returns the canonical object path `v1/<triple>/<swift>/<fingerprint>.tar.gz`.
    #[must_use]
    pub fn object_path(&self) -> String {
        format!(
            "v1/{}/{}/{}.tar.gz",
            self.triple, self.swift_version, self.fingerprint
        )
    }

    /// Returns the canonical manifest sidecar path `v1/<triple>/<swift>/<fingerprint>.manifest.json`.
    #[must_use]
    pub fn manifest_path(&self) -> String {
        format!(
            "v1/{}/{}/{}.manifest.json",
            self.triple, self.swift_version, self.fingerprint
        )
    }
}

/// Non-secret metadata manifest stored alongside each remote binary cache archive.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteCacheManifest {
    /// Remote cache manifest schema version (`1`).
    pub schema_version: u32,
    /// Content-addressed key for this cached artifact.
    pub key: RemoteCacheKey,
    /// Verified lowercase `SHA-256` hex digest of the `.tar.gz` archive.
    pub archive_sha256: String,
    /// Exact compressed `.tar.gz` byte count.
    pub archive_bytes: u64,
    /// Logical artifact name (for example `Harbour-XCFrameworks`).
    pub artifact_name: String,
    /// `xdev` version that produced the artifact.
    pub xdev_version: String,
}

/// Configuration for generating parked offline `stackflip/setup-xsim` `GitHub` Actions workflows.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CiWorkflowConfig {
    /// Workflow display name.
    pub workflow_name: String,
    /// Number of test shards (`1..=32`).
    pub shards: u16,
    /// Enable optional shared remote binary cache environment variables and steps.
    pub remote_cache: bool,
    /// Optional `--min-coverage` percentage threshold (`0..=100`).
    pub min_coverage_pct: Option<u8>,
    /// Include `xdev build --release` `.ipa` packaging step.
    pub include_release_ipa: bool,
    /// Include `--upload` (`xtoolbox upload` / `TestFlight`) handoff flag.
    pub upload_testflight: bool,
    /// Optional app name used for generated `.ipa` filenames.
    pub app_name: Option<String>,
}

impl Default for CiWorkflowConfig {
    fn default() -> Self {
        Self {
            workflow_name: "xdev iOS CI".to_owned(),
            shards: 2,
            remote_cache: false,
            min_coverage_pct: None,
            include_release_ipa: false,
            upload_testflight: false,
            app_name: None,
        }
    }
}

/// Renders a parked offline `stackflip/setup-xsim@v1` workflow YAML targeting `ubuntu-latest`,
/// `ubuntu-24.04-arm`, and `macos-15`.
///
/// # Errors
///
/// Returns [`XdevError`] when `shards` is out of `1..=32`, `min_coverage_pct > 100`, or the
/// workflow name contains control characters.
pub fn render_setup_xsim_workflow(cfg: &CiWorkflowConfig) -> Result<String, XdevError> {
    if cfg.shards == 0 || cfg.shards > CI_SHARDS_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "--shards must be within 1..={CI_SHARDS_MAX}, got {}",
                cfg.shards
            ),
        ));
    }
    if cfg.min_coverage_pct.is_some_and(|pct| pct > 100) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "min_coverage_pct must be within 0..=100",
        ));
    }
    let clean_name = cfg.workflow_name.trim();
    if clean_name.is_empty() || clean_name.contains('\n') || clean_name.contains('\r') {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "CI workflow name must be a single non-empty line",
        ));
    }
    let shard_list: String = (1..=cfg.shards)
        .map(|s| s.to_string())
        .collect::<Vec<String>>()
        .join(", ");

    let mut out = String::new();
    push_fmt(&mut out, format_args!("name: {clean_name}\n\n"));
    out.push_str("on:\n  push:\n    branches: [main]\n  pull_request:\n  workflow_dispatch:\n\n");
    out.push_str("permissions:\n  contents: read\n\n");
    if cfg.remote_cache {
        out.push_str(
            "env:\n  XDEV_REMOTE_CACHE_URL: ${{ vars.XDEV_REMOTE_CACHE_URL }}\n  XDEV_REMOTE_CACHE_TOKEN: ${{ secrets.XDEV_REMOTE_CACHE_TOKEN }}\n\n",
        );
    }
    push_fmt(
        &mut out,
        format_args!(
            "jobs:\n  ios-ci:\n    name: iOS (${{{{ matrix.os }}}} / shard ${{{{ matrix.shard }}}})\n    runs-on: ${{{{ matrix.os }}}}\n    strategy:\n      fail-fast: false\n      matrix:\n        os: [ubuntu-latest, ubuntu-24.04-arm, macos-15]\n        shard: [{shard_list}]\n    steps:\n      - name: Checkout application project\n        uses: actions/checkout@v4\n        with:\n          persist-credentials: false\n\n      - name: Set up xsim and xdev (Linux)\n        if: runner.os == 'Linux'\n        uses: stackflip/setup-xsim@v1\n        with:\n          xdev: true\n\n      - name: Verify host toolchain\n        run: xdev doctor --json\n\n      - name: Inspect build graph plan\n        run: xdev plan --configuration Debug --json\n"
        ),
    );
    append_optional_ci_steps(&mut out, cfg);
    Ok(out)
}

fn append_optional_ci_steps(out: &mut String, cfg: &CiWorkflowConfig) {
    if cfg.remote_cache {
        out.push_str(
            "\n      - name: Check remote SwiftPM/XCFramework binary cache\n        if: env.XDEV_REMOTE_CACHE_URL != ''\n        run: xdev cache status --json\n",
        );
    }
    if let Some(min_cov) = cfg.min_coverage_pct {
        push_fmt(
            out,
            format_args!(
                "\n      - name: Coverage gate reminder\n        run: echo \"Enforcing LCOV minimum coverage {min_cov}% across shard ${{{{ matrix.shard }}}}/{}\"\n",
                cfg.shards
            ),
        );
    }
    if cfg.include_release_ipa {
        let app_file = cfg
            .app_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("App");
        let upload_flag = if cfg.upload_testflight {
            " --upload"
        } else {
            ""
        };
        push_fmt(
            out,
            format_args!(
                "\n      - name: Package release AppStore IPA\n        if: matrix.shard == 1\n        run: xdev build . --release --export-method app-store --output dist/{app_file}.ipa{upload_flag} --json\n"
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn write_sample_macho(path: &Path) {
        let mut out = Vec::new();
        out.extend_from_slice(&0xfeed_facfu32.to_le_bytes());
        out.extend_from_slice(&0x0100_000cu32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&24u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0x0000_0032u32.to_le_bytes());
        out.extend_from_slice(&24u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes()); // ios_device
        out.extend_from_slice(&[0u8; 12]);
        fs::write(path, out).unwrap();
    }

    #[test]
    fn ipa_crc_spans_multiple_buffers_and_rejects_mismatch() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        fs::create_dir(&app).unwrap();
        let bytes = vec![42; 65_537];
        fs::write(app.join("asset"), &bytes).unwrap();
        let ipa = dir.path().join("Demo.ipa");
        package_app_to_ipa(&app, &ipa).unwrap();
        let (mut file, entries) = open_ipa(&ipa).unwrap();
        let mut entry = entries
            .into_iter()
            .find(|entry| entry.name == "Payload/Demo.app/asset")
            .unwrap();
        // Independent reference from zlib.crc32(bytes([42]) * 65537).
        assert_eq!(entry.crc32, 0xf93a_956a);
        let mut output = Vec::new();
        stream_zip_entry(&mut file, &entry, &ipa, &mut output).unwrap();
        assert_eq!(output, bytes);

        entry.crc32 ^= 1;
        let err = stream_zip_entry(&mut file, &entry, &ipa, &mut std::io::sink()).unwrap_err();
        assert!(err.message().contains("CRC32"));
    }

    /// An app with every kind of entry and files on both sides of the chunk boundary.
    fn write_mixed_app(app: &Path) {
        fs::create_dir_all(app.join("Assets/Empty")).unwrap();
        let mut state = 1_u32;
        let mut noise = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    state.to_be_bytes()[0]
                })
                .collect()
        };
        fs::write(app.join("Demo"), noise(CHUNK_BYTES + 1)).unwrap();
        fs::write(app.join("main.jsbundle"), b"let a=1;".repeat(150_000)).unwrap();
        fs::write(app.join("exact"), noise(CHUNK_BYTES)).unwrap();
        fs::write(app.join("nothing"), b"").unwrap();
        for index in 0..600 {
            let bytes = format!("asset {index} ").repeat(index % 7);
            fs::write(app.join(format!("Assets/{index:03}.txt")), bytes).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("Demo", app.join("Current")).unwrap();
    }

    fn package_with_workers(app: &Path, ipa: &Path, workers: usize) -> (usize, u64) {
        let entries = collect_app_entries(&fs::canonicalize(app).unwrap(), "Demo.app").unwrap();
        let workers = NonZeroUsize::new(workers).unwrap();
        write_zip_entries(File::create(ipa).unwrap(), ipa, &entries, workers).unwrap()
    }

    #[test]
    fn ipa_bytes_do_not_depend_on_worker_count() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        write_mixed_app(&app);
        let serial = dir.path().join("serial.ipa");
        let written = package_with_workers(&app, &serial, 1);
        let expected = fs::read(&serial).unwrap();
        for workers in [2, 8] {
            let ipa = dir.path().join(format!("{workers}.ipa"));
            assert_eq!(package_with_workers(&app, &ipa, workers), written);
            assert!(fs::read(&ipa).unwrap() == expected, "{workers} workers");
        }
        let public = dir.path().join("public.ipa");
        package_app_to_ipa(&app, &public).unwrap();
        assert!(fs::read(&public).unwrap() == expected);
    }

    #[test]
    fn chunked_ipa_entries_keep_plain_headers_and_original_bytes() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        write_mixed_app(&app);
        let ipa = dir.path().join("Demo.ipa");
        package_with_workers(&app, &ipa, 4);
        let archive = fs::read(&ipa).unwrap();
        let (mut file, entries) = open_ipa(&ipa).unwrap();
        let mut end = 0;
        for entry in &entries {
            // No gaps, data descriptors, extra fields or ZIP64: entries follow each other directly.
            assert_eq!(entry.local_header_offset, end);
            let header = usize::try_from(entry.local_header_offset).unwrap();
            assert_eq!(read_le_u16(&archive, header + 4), Some(ZIP_VERSION_NEEDED));
            assert_eq!(read_le_u16(&archive, header + 6), Some(0));
            assert_eq!(read_le_u16(&archive, header + 28), Some(0));
            end = entry.data_offset + entry.compressed_size;

            let mut raw = Vec::new();
            stream_zip_entry(&mut file, entry, &ipa, &mut raw).unwrap();
            if entry.name.ends_with('/') {
                assert_eq!(raw, b"");
            } else if entry.is_symlink() {
                assert_eq!(raw, b"Demo");
            } else {
                let rel = entry.name.strip_prefix("Payload/Demo.app/").unwrap();
                assert!(raw == fs::read(app.join(rel)).unwrap(), "{rel}");
            }
        }
        assert_eq!(
            read_le_u32(&archive, usize::try_from(end).unwrap()),
            Some(ZIP_CD_SIG)
        );
        assert!(entries.len() > 600);
    }

    /// Devices and App Store tools do not use our reader, so an Apple extractor must agree with it.
    #[cfg(target_os = "macos")]
    #[test]
    fn apple_ditto_extracts_chunked_entries_unchanged() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        write_mixed_app(&app);
        let ipa = dir.path().join("Demo.ipa");
        package_with_workers(&app, &ipa, 4);
        let out = dir.path().join("out");
        let status = std::process::Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .args([&ipa, &out])
            .status()
            .unwrap();
        assert!(status.success());
        let mut files = 0;
        for entry in collect_app_entries(&fs::canonicalize(&app).unwrap(), "Demo.app").unwrap() {
            if let AppEntryKind::Regular(source, _) = &entry.kind {
                let unpacked = fs::read(out.join(&entry.zip_name)).unwrap();
                assert!(unpacked == fs::read(source).unwrap(), "{}", entry.zip_name);
                files += 1;
            }
        }
        assert_eq!(files, 604);
        let link = fs::read_link(out.join("Payload/Demo.app/Current")).unwrap();
        assert_eq!(link, Path::new("Demo"));
    }

    #[test]
    fn bundle_reader_batches_small_files_and_splits_large_ones() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        fs::create_dir(&app).unwrap();
        for index in 0..1_000 {
            fs::write(app.join(format!("{index:04}")), [1; 100]).unwrap();
        }
        fs::write(app.join("large"), vec![2; CHUNK_BYTES * 2]).unwrap();
        let entries = collect_app_entries(&fs::canonicalize(&app).unwrap(), "Demo.app").unwrap();
        let mut reader = BundleReader {
            entries: entries.iter(),
            open: None,
        };
        let (mut chunks, mut files, mut raw) = (0, 0, 0);
        while let Some(chunk) = reader.next_chunk().unwrap() {
            assert!(chunk.bytes.len() <= CHUNK_BYTES);
            assert!(chunk.runs.len() <= CHUNK_RUNS_MAX);
            chunks += 1;
            files += chunk.runs.iter().filter(|run| run.ends_file).count();
            raw += chunk.bytes.len();
        }
        assert_eq!(files, 1_001);
        assert_eq!(raw, 100_000 + CHUNK_BYTES * 2);
        assert!(chunks <= 6, "{chunks} chunks");
    }

    #[test]
    fn failed_packaging_reports_the_error_and_leaves_no_partial_archive() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        write_mixed_app(&app);
        let entries = collect_app_entries(&fs::canonicalize(&app).unwrap(), "Demo.app").unwrap();
        let ipa = dir.path().join("Demo.ipa");
        for workers in [1, 4] {
            let workers = NonZeroUsize::new(workers).unwrap();
            let (stage, _) = StagedFile::create(&ipa).unwrap();
            // A read-only handle fails on the first real write, like a full disk.
            let read_only = File::open(stage.path()).unwrap();
            let err = write_zip_entries(read_only, stage.path(), &entries, workers).unwrap_err();
            assert_eq!(err.code(), ErrorCode::IoError);

            // A file that disappears after the bundle was listed fails half-way through.
            fs::rename(app.join("main.jsbundle"), dir.path().join("moved")).unwrap();
            let file = File::create(stage.path()).unwrap();
            let err = write_zip_entries(file, stage.path(), &entries, workers).unwrap_err();
            assert!(err.message().contains("main.jsbundle"));
            fs::rename(dir.path().join("moved"), app.join("main.jsbundle")).unwrap();
            drop(stage);
        }
        let left: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[test]
    fn packages_and_validates_signed_app_store_ipa_and_rejects_bad_entitlements() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        fs::create_dir_all(&app).unwrap();
        write_sample_macho(&app.join("Demo"));
        fs::write(
            app.join("Info.plist"),
            br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.stackflip.demo</string>
  <key>CFBundleVersion</key><string>42</string>
  <key>CFBundleShortVersionString</key><string>1.2.0</string>
  <key>CFBundleExecutable</key><string>Demo</string>
  <key>MinimumOSVersion</key><string>16.4</string>
  <key>UIDeviceFamily</key><array><integer>1</integer></array>
</dict></plist>"#,
        )
        .unwrap();
        fs::write(
            app.join("embedded.mobileprovision"),
            br#"<plist version="1.0"><dict><key>Entitlements</key><dict><key>get-task-allow</key><false/></dict></dict></plist>"#,
        )
        .unwrap();

        assert!(package_app_to_ipa(&app, &app.join("Demo")).is_err());
        assert!(package_app_to_ipa(&app, &app.join("out/Demo.ipa")).is_err());
        assert!(!app.join("out").exists());
        let ipa = dir.path().join("Demo.ipa");
        let pkg = package_app_to_ipa(&app, &ipa).unwrap();
        assert!(pkg.entries_written >= 3);
        assert_eq!(pkg.sha256.len(), 64);

        let report = validate_release_ipa(&ipa, ExportMethod::AppStore, true).unwrap();
        assert_eq!(report.bundle_identifier, "dev.stackflip.demo");
        assert!(report.has_mobileprovision);
        assert_eq!(report.get_task_allow, Some(false));

        // Negative: get-task-allow=true must be rejected in AppStore mode.
        fs::write(
            app.join("embedded.mobileprovision"),
            br#"<plist version="1.0"><dict><key>Entitlements</key><dict><key>get-task-allow</key><true/></dict></dict></plist>"#,
        )
        .unwrap();
        let bad_ipa = dir.path().join("Bad.ipa");
        package_app_to_ipa(&app, &bad_ipa).unwrap();
        let err = validate_release_ipa(&bad_ipa, ExportMethod::AppStore, true).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);
        assert!(err.message().contains("get-task-allow"));
    }

    #[test]
    fn lcov_merge_summary_and_min_coverage_gate_work_deterministically() {
        let s1 = "TN:shard1\nSF:src/App.swift\nFN:1,main\nFNDA:1,main\nDA:1,1\nDA:2,0\nBRDA:2,0,0,-\nLF:2\nLH:1\nend_of_record\n";
        let s2 = "TN:shard2\nSF:src/App.swift\nFN:1,main\nFNDA:2,main\nDA:1,0\nDA:2,1\nBRDA:2,0,0,1\nLF:2\nLH:1\nend_of_record\n";
        let r1 = parse_lcov(s1).unwrap();
        let r2 = parse_lcov(s2).unwrap();
        let merged = merge_lcov_reports(&[r1, r2]);
        let summary = summarize_lcov(&merged);
        assert_eq!(summary.lines_found, 2);
        assert_eq!(summary.lines_hit, 2);
        assert_eq!(summary.branches_hit, 1);
        assert_eq!(summary.line_coverage_bps, 10_000);
        enforce_min_coverage(&summary, 100.0).unwrap();

        let rendered = emit_lcov(&merged);
        assert_eq!(parse_lcov(&rendered).unwrap(), merged);
    }

    #[test]
    fn shards_tests_disjointly_and_redacts_cache_tokens() {
        let devices = vec!["sim-1".to_owned(), "sim-2".to_owned()];
        let tests = vec![
            TestCaseSpec {
                id: "A".to_owned(),
                estimated_duration_ms: 100,
            },
            TestCaseSpec {
                id: "B".to_owned(),
                estimated_duration_ms: 500,
            },
            TestCaseSpec {
                id: "C".to_owned(),
                estimated_duration_ms: 400,
            },
        ];
        let shards = plan_test_shards(&devices, &tests, ShardStrategy::DurationBalanced).unwrap();
        assert_eq!(shards.len(), 2);
        let total: usize = shards.iter().map(|s| s.tests.len()).sum();
        assert_eq!(total, 3);

        let token = RedactedCacheToken::new("super-secret-token-xyz").unwrap();
        assert_eq!(format!("{token:?}"), "[REDACTED]");
        assert_eq!(format!("{token}"), "[REDACTED]");

        let key = RemoteCacheKey {
            triple: "arm64-apple-ios".to_owned(),
            swift_version: "6.2.0".to_owned(),
            fingerprint: "deadbeef".to_owned(),
        };
        key.validate().unwrap();
        assert_eq!(
            key.object_path(),
            "v1/arm64-apple-ios/6.2.0/deadbeef.tar.gz"
        );

        let yml = render_setup_xsim_workflow(&CiWorkflowConfig::default()).unwrap();
        assert!(yml.contains("stackflip/setup-xsim@v1"));
        assert!(yml.contains("ubuntu-latest"));
        assert!(yml.contains("ubuntu-24.04-arm"));
        assert!(yml.contains("macos-15"));
    }
}
