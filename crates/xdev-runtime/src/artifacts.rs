//! Resumable, advisory-locked Maven Central XCFramework fetcher and safe streaming tar extractor.
//!
//! Enforces strict per-archive byte caps, SHA-256 hashing, advisory `flock` locking (preventing
//! concurrent `.part` corruption), and tar entry path-traversal / symlink-escape rejection.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::usbmux::retry_interrupted;
use flate2::read::GzDecoder;
use rustix::fs::{FlockOperation, Mode, OFlags, flock};
use sha2::{Digest, Sha256};
use tar::{Archive, EntryType};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::BuildConfiguration;

/// Maximum compressed download size accepted for a single Maven artifact (512 MiB).
pub const ARTIFACT_ARCHIVE_BYTES_MAX: u64 = 512 * 1024 * 1024;

/// Maximum total uncompressed bytes allowed while extracting a single archive (2 GiB).
pub const ARTIFACT_EXTRACT_BYTES_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum tar entries permitted in a single extracted archive.
pub const ARTIFACT_ENTRIES_MAX: usize = 65_536;

/// Maximum bytes read when downloading a `.sha256` or `.sha1` digest sidecar.
const DIGEST_RESPONSE_BYTES_MAX: u64 = 4096;

/// Fixed streaming copy buffer size (64 KiB).
const STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// Maximum failed download attempts in a row. The count restarts when the partial file grows.
const DOWNLOAD_FAILURES_MAX: u32 = 6;

/// Maximum download attempts for one archive, including attempts that made progress.
const DOWNLOAD_ATTEMPTS_MAX: u32 = 160;

/// Maximum requests for one checksum sidecar.
const DIGEST_ATTEMPTS_MAX: u32 = 5;

/// Longest silence accepted from an HTTP server, before or within a response.
pub(crate) const HTTP_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Default Maven Central base URL for official React Native and Hermes artifacts.
pub const MAVEN_CENTRAL_BASE_URL: &str = "https://repo1.maven.org/maven2";

/// Minimum wall-clock interval between progress updates on `stderr`.
const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_secs(2);

/// Minimum entry interval between periodic extraction progress messages.
const EXTRACT_PROGRESS_ENTRY_STEP: usize = 500;

fn emit_progress_line(sink: &mut Option<&mut dyn Write>, line: &str) {
    if let Some(writer) = sink.as_deref_mut() {
        let mut msg = String::with_capacity(line.len() + 1);
        msg.push_str(line);
        msg.push('\n');
        drop(writer.write_all(msg.as_bytes()));
        drop(writer.flush());
    }
}

fn format_mib_tenths(bytes: u64) -> String {
    let tenths = u128::from(bytes).saturating_mul(10) / (1024 * 1024);
    let tenths = if bytes > 0 { tenths.max(1) } else { 0 };
    format!("{}.{} MiB", tenths / 10, tenths % 10)
}

fn format_speed_mib_per_sec(bytes: u64, elapsed: Duration) -> String {
    let ms = elapsed.as_millis().max(1);
    let tenths = u128::from(bytes).saturating_mul(10_000) / (1024_u128 * 1024 * ms);
    format!("{}.{} MiB/s", tenths / 10, tenths % 10)
}

fn archive_display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Policy controlling network access and mirror overrides when fetching Maven artifacts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactFetchPolicy {
    /// Optional override replacing [`MAVEN_CENTRAL_BASE_URL`] (from `XDEV_MAVEN_BASE_URL`).
    pub maven_base_url: Option<String>,
    /// When `true`, reject network fetches if a required archive is absent from cache.
    pub offline: bool,
}

/// Resolved extracted `.xcframework` paths and verified archive SHA-256 digests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedArtifactSet {
    /// Extracted `React.xcframework` directory and archive SHA-256.
    pub react_core: (PathBuf, String),
    /// Extracted `ReactNativeDependencies.xcframework` directory and archive SHA-256.
    pub react_dependencies: (PathBuf, String),
    /// Extracted `hermesvm.xcframework` or `hermes.xcframework` directory and archive SHA-256.
    pub hermes: (PathBuf, String),
}

/// Descriptor for one Maven Central XCFramework tarball.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MavenArtifactSpec {
    /// Logical artifact identifier (`react-native-core`, `react-native-dependencies`, `hermes`).
    pub name: String,
    /// Upstream version string.
    pub version: String,
    /// Full HTTPS download URL.
    #[serde(serialize_with = "serialize_url")]
    pub url: String,
    /// Relative path to the expected `.xcframework` inside the extracted directory.
    pub framework_rel_path: PathBuf,
}

fn serialize_url<S: serde::Serializer>(url: &str, serializer: S) -> Result<S::Ok, S::Error> {
    if url.contains(['@', '?', '#']) {
        serializer.serialize_str("[REDACTED]")
    } else {
        serializer.serialize_str(url)
    }
}

/// Complete trio of Maven Central artifacts needed to compile an RN/Expo iOS app on Linux.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MavenArtifactSet {
    /// `React.xcframework` (+ `ReactNativeHeaders.xcframework` on RN >= 0.88).
    pub react_core: MavenArtifactSpec,
    /// `ReactNativeDependencies.xcframework`.
    pub react_dependencies: MavenArtifactSpec,
    /// `hermesvm.xcframework` (Hermes V1) or `hermes.xcframework` (Hermes V0).
    pub hermes: MavenArtifactSpec,
}

/// Resolves the exact Hermes version shipped with the installed `react-native` package.
///
/// Checks RN 0.86+ `sdks/.hermesv1version`, `sdks/hermes-engine/version.properties`, and
/// RN <= 0.81 `sdks/.hermesversion` in that order.
///
/// # Errors
///
/// Returns [`XdevError`] if none of the version files exist or contain a valid version string.
pub fn resolve_hermes_version(rn_root: &Path) -> Result<String, XdevError> {
    let v1_path = rn_root.join("sdks").join(".hermesv1version");
    if v1_path.is_file() {
        let raw = read_small_file(&v1_path)?;
        let trimmed = raw.trim().trim_start_matches("hermes-v");
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }

    let props_path = rn_root
        .join("sdks")
        .join("hermes-engine")
        .join("version.properties");
    if props_path.is_file() {
        let raw = read_small_file(&props_path)?;
        for line in raw.lines() {
            if let Some(val) = line.trim().strip_prefix("HERMES_VERSION_NAME=")
                && !val.trim().is_empty()
            {
                return Ok(val.trim().to_owned());
            }
        }
    }

    let v0_path = rn_root.join("sdks").join(".hermesversion");
    if v0_path.is_file() {
        let raw = read_small_file(&v0_path)?;
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }

    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "could not determine Hermes version under {}",
            rn_root.join("sdks").display()
        ),
    ))
}

fn is_legacy_hermes_v0_version(hermes_version: &str) -> bool {
    hermes_version.starts_with("hermes-")
}

/// Resolves the Maven base URL, honoring a non-empty `override_url` if supplied.
#[must_use]
pub fn resolve_maven_base_url(override_url: Option<&str>) -> String {
    match override_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => custom.trim_end_matches('/').to_owned(),
        None => MAVEN_CENTRAL_BASE_URL.to_owned(),
    }
}

/// Computes the official Maven Central URLs for React Native and Hermes iOS XCFrameworks.
#[must_use]
pub fn maven_artifact_urls(
    rn_version: &str,
    hermes_version: &str,
    config: BuildConfiguration,
) -> MavenArtifactSet {
    maven_artifact_urls_with_base(MAVEN_CENTRAL_BASE_URL, rn_version, hermes_version, config)
}

/// Computes Maven URLs rooted at `base_url` for React Native and Hermes iOS XCFrameworks.
#[must_use]
pub fn maven_artifact_urls_with_base(
    base_url: &str,
    rn_version: &str,
    hermes_version: &str,
    config: BuildConfiguration,
) -> MavenArtifactSet {
    let base = base_url.trim_end_matches('/');
    let flavor = match config {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let rn_base = format!(
        "{base}/com/facebook/react/react-native-artifacts/{rn_version}/react-native-artifacts-{rn_version}"
    );
    let hermes = if is_legacy_hermes_v0_version(hermes_version) {
        MavenArtifactSpec {
            name: "hermes".to_owned(),
            version: rn_version.to_owned(),
            url: format!("{rn_base}-hermes-ios-{flavor}.tar.gz"),
            framework_rel_path: PathBuf::from(
                "destroot/Library/Frameworks/universal/hermes.xcframework",
            ),
        }
    } else {
        MavenArtifactSpec {
            name: "hermes".to_owned(),
            version: hermes_version.to_owned(),
            url: format!(
                "{base}/com/facebook/hermes/hermes-ios/{hermes_version}/hermes-ios-{hermes_version}-hermes-ios-{flavor}.tar.gz"
            ),
            framework_rel_path: PathBuf::from(
                "destroot/Library/Frameworks/universal/hermesvm.xcframework",
            ),
        }
    };
    MavenArtifactSet {
        react_core: MavenArtifactSpec {
            name: "react-native-core".to_owned(),
            version: rn_version.to_owned(),
            url: format!("{rn_base}-reactnative-core-{flavor}.tar.gz"),
            framework_rel_path: PathBuf::from("React.xcframework"),
        },
        react_dependencies: MavenArtifactSpec {
            name: "react-native-dependencies".to_owned(),
            version: rn_version.to_owned(),
            url: format!("{rn_base}-reactnative-dependencies-{flavor}.tar.gz"),
            framework_rel_path: PathBuf::from(
                "packages/react-native/third-party/ReactNativeDependencies.xcframework",
            ),
        },
        hermes,
    }
}

/// Downloads and extracts all three core XCFrameworks concurrently in a scoped thread pool.
///
/// # Errors
///
/// Returns the first [`XdevError`] if any artifact fetch, digest verification, or extraction fails.
pub fn fetch_maven_artifact_set(
    specs: &MavenArtifactSet,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
    policy: &ArtifactFetchPolicy,
) -> Result<FetchedArtifactSet, XdevError> {
    fetch_maven_artifact_set_with_progress(specs, cache_dir, frameworks_dir, config, policy, true)
}

/// Downloads and extracts all three core XCFrameworks concurrently, optionally streaming
/// human-readable download and extraction progress to `stderr`.
///
/// # Errors
///
/// Returns the first [`XdevError`] if any artifact fetch, digest verification, or extraction fails.
pub fn fetch_maven_artifact_set_with_progress(
    specs: &MavenArtifactSet,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
    policy: &ArtifactFetchPolicy,
    emit_progress: bool,
) -> Result<FetchedArtifactSet, XdevError> {
    std::thread::scope(|scope| {
        let h_core = scope.spawn(|| {
            ensure_artifact_extracted_with_progress(
                &specs.react_core,
                cache_dir,
                frameworks_dir,
                config,
                policy,
                emit_progress,
            )
        });
        let h_deps = scope.spawn(|| {
            ensure_artifact_extracted_with_progress(
                &specs.react_dependencies,
                cache_dir,
                frameworks_dir,
                config,
                policy,
                emit_progress,
            )
        });
        let h_hermes = scope.spawn(|| {
            ensure_artifact_extracted_with_progress(
                &specs.hermes,
                cache_dir,
                frameworks_dir,
                config,
                policy,
                emit_progress,
            )
        });
        let react_core = join_fetch_thread(h_core, "react-native-core")?;
        let react_dependencies = join_fetch_thread(h_deps, "react-native-dependencies")?;
        let hermes = join_fetch_thread(h_hermes, "hermes")?;
        Ok(FetchedArtifactSet {
            react_core,
            react_dependencies,
            hermes,
        })
    })
}

fn join_fetch_thread(
    handle: std::thread::ScopedJoinHandle<'_, Result<(PathBuf, String), XdevError>>,
    label: &str,
) -> Result<(PathBuf, String), XdevError> {
    handle.join().map_err(|_| {
        XdevError::new(
            ErrorCode::IoError,
            format!("artifact worker thread terminated unexpectedly for {label}"),
        )
    })?
}

/// Downloads (if missing, with advisory `flock` + HTTP range resume) and safely extracts a
/// `.tar.gz` artifact, returning the extracted `.xcframework` path and archive SHA-256 hex digest.
///
/// # Errors
///
/// Returns [`XdevError`] on lock, network, digest, size-cap, tar-safety, or post-extract failure.
pub fn ensure_artifact_extracted(
    spec: &MavenArtifactSpec,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
) -> Result<(PathBuf, String), XdevError> {
    ensure_artifact_extracted_with_policy(
        spec,
        cache_dir,
        frameworks_dir,
        config,
        &ArtifactFetchPolicy::default(),
    )
}

/// Policy-aware variant of [`ensure_artifact_extracted`] enforcing offline checks and custom mirrors.
///
/// # Errors
///
/// Returns [`XdevError`] on lock, offline rejection, network, digest, size-cap, or extraction error.
pub fn ensure_artifact_extracted_with_policy(
    spec: &MavenArtifactSpec,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
    policy: &ArtifactFetchPolicy,
) -> Result<(PathBuf, String), XdevError> {
    ensure_artifact_extracted_with_progress(spec, cache_dir, frameworks_dir, config, policy, true)
}

/// Progress-controlled variant of [`ensure_artifact_extracted_with_policy`].
///
/// # Errors
///
/// Returns [`XdevError`] on lock, offline rejection, network, digest, size-cap, or extraction error.
pub fn ensure_artifact_extracted_with_progress(
    spec: &MavenArtifactSpec,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
    policy: &ArtifactFetchPolicy,
    emit_progress: bool,
) -> Result<(PathBuf, String), XdevError> {
    validate_artifact_spec(spec)?;
    fs::create_dir_all(cache_dir).map_err(|err| XdevError::io(cache_dir, &err))?;
    fs::create_dir_all(frameworks_dir).map_err(|err| XdevError::io(frameworks_dir, &err))?;

    let flavor = match config {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let stem = cache_archive_stem(spec, flavor, policy);
    let archive_path = cache_dir.join(format!("{stem}.tar.gz"));
    let sha_sidecar = append_suffix(&archive_path, ".sha256");
    let lock_path = cache_dir.join(format!("{stem}.lock"));
    let lock_file = open_cache_file(&lock_path, OFlags::WRONLY | OFlags::CREATE)?;
    retry_interrupted(|| flock(&lock_file, FlockOperation::LockExclusive).map_err(Into::into))
        .map_err(|err| XdevError::io(&lock_path, &err))?;

    let mut stderr = std::io::stderr();
    let mut progress: Option<&mut dyn Write> = emit_progress.then_some(&mut stderr);
    let result = ensure_artifact_locked(
        spec,
        &archive_path,
        &sha_sidecar,
        frameworks_dir,
        flavor,
        policy,
        &mut progress,
    );
    let unlock_res =
        retry_interrupted(|| flock(&lock_file, FlockOperation::Unlock).map_err(Into::into))
            .map_err(|err| {
                XdevError::new(ErrorCode::IoError, format!("failed unlocking cache: {err}"))
            });
    let out = result?;
    unlock_res?;
    Ok(out)
}

fn open_cache_file(path: &Path, flags: OFlags) -> Result<File, XdevError> {
    let flags = flags | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let fd = retry_interrupted(|| {
        rustix::fs::open(path, flags, Mode::RUSR | Mode::WUSR).map_err(Into::into)
    })
    .map_err(|err| XdevError::io(path, &err))?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(|err| XdevError::io(path, &err))?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "unsafe artifact cache file",
        ));
    }
    Ok(file)
}

fn staging_path(dest: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
    append_suffix(dest, &format!(".staging.{}.{suffix}", std::process::id()))
}

fn write_digest(dest: &Path, digest: &str) -> Result<(), XdevError> {
    let tmp = staging_path(dest);
    let mut file = open_cache_file(&tmp, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?;
    file.write_all(format!("{digest}\n").as_bytes())
        .and_then(|()| retry_interrupted(|| file.sync_all()))
        .and_then(|()| fs::rename(&tmp, dest))
        .map_err(|err| {
            drop(fs::remove_file(&tmp));
            XdevError::io(dest, &err)
        })
}

fn read_small_file(path: &Path) -> Result<String, XdevError> {
    let mut text = String::new();
    File::open(path)
        .and_then(|file| {
            file.take(DIGEST_RESPONSE_BYTES_MAX + 1)
                .read_to_string(&mut text)
        })
        .map_err(|err| XdevError::io(path, &err))?;
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > DIGEST_RESPONSE_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "artifact metadata too large",
        ));
    }
    Ok(text)
}

fn ensure_artifact_locked(
    spec: &MavenArtifactSpec,
    archive_path: &Path,
    sha_sidecar: &Path,
    frameworks_dir: &Path,
    flavor: &str,
    policy: &ArtifactFetchPolicy,
    progress: &mut Option<&mut dyn Write>,
) -> Result<(PathBuf, String), XdevError> {
    if let Ok(meta) = fs::symlink_metadata(archive_path) {
        if !meta.is_file() || meta.len() > ARTIFACT_ARCHIVE_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "unsafe or oversized cached archive",
            ));
        }
    } else {
        if policy.offline {
            return Err(XdevError::new(
                ErrorCode::IoError,
                format!(
                    "offline mode enabled (XDEV_OFFLINE) and artifact not cached: {}",
                    archive_path.display()
                ),
            )
            .with_hint("unset XDEV_OFFLINE or populate the artifact cache before building"));
        }
        let sha256_hex = download_and_verify(&spec.url, archive_path, &spec.name, progress)?;
        return finish_artifact_extract(
            spec,
            archive_path,
            frameworks_dir,
            flavor,
            sha256_hex,
            progress,
        );
    }

    if let Some(reused) =
        reuse_verified_extraction(spec, archive_path, sha_sidecar, frameworks_dir, flavor)?
    {
        return Ok(reused);
    }
    let sha256_hex = verify_cached_or_upstream_archive(spec, archive_path, sha_sidecar, policy)?;
    finish_artifact_extract(
        spec,
        archive_path,
        frameworks_dir,
        flavor,
        sha256_hex,
        progress,
    )
}

/// Returns the folder extracted earlier from this archive without hashing the archive again.
///
/// The folder is only created after its archive passed SHA-256 verification, and its name carries
/// the digest. `None` means that link is missing or in doubt, so the caller must hash the archive:
/// no usable recorded digest, no complete folder for it, or an archive changed since extraction.
/// This function never extracts.
fn reuse_verified_extraction(
    spec: &MavenArtifactSpec,
    archive_path: &Path,
    sha_sidecar: &Path,
    frameworks_dir: &Path,
    flavor: &str,
) -> Result<Option<(PathBuf, String)>, XdevError> {
    let Some(recorded) = read_recorded_digest(sha_sidecar)? else {
        return Ok(None);
    };
    if recorded.len() != 64 || !recorded.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let extract_root = artifact_extract_root(spec, frameworks_dir, flavor, &recorded);
    let info = extract_root
        .join(&spec.framework_rel_path)
        .join("Info.plist");
    if extract_root.is_symlink() || !info.is_file() {
        return Ok(None);
    }
    if !unchanged_since_extraction(archive_path, &info)? {
        return Ok(None);
    }
    let bundle_path = resolve_extracted_bundle(spec, &extract_root)?;
    Ok(Some((bundle_path, recorded)))
}

/// Reports whether the archive was last written, replaced, or renamed before `extracted` appeared.
///
/// Compares change times (`ctime`), because extraction sets modification times from the archive
/// and a copy can preserve them. When unsure this returns `false`, which only costs one hash.
fn unchanged_since_extraction(archive_path: &Path, extracted: &Path) -> Result<bool, XdevError> {
    let changed_at = |path: &Path| {
        fs::metadata(path)
            .map(|meta| (meta.ctime(), meta.ctime_nsec()))
            .map_err(|err| XdevError::io(path, &err))
    };
    Ok(changed_at(archive_path)? <= changed_at(extracted)?)
}

fn artifact_extract_root(
    spec: &MavenArtifactSpec,
    frameworks_dir: &Path,
    flavor: &str,
    sha256_hex: &str,
) -> PathBuf {
    let short_sha = sha256_hex.get(..16).unwrap_or(sha256_hex);
    frameworks_dir.join(format!(
        "{}-{}-{flavor}-{short_sha}",
        spec.name, spec.version
    ))
}

fn finish_artifact_extract(
    spec: &MavenArtifactSpec,
    archive_path: &Path,
    frameworks_dir: &Path,
    flavor: &str,
    sha256_hex: String,
    progress: &mut Option<&mut dyn Write>,
) -> Result<(PathBuf, String), XdevError> {
    let extract_root = artifact_extract_root(spec, frameworks_dir, flavor, &sha256_hex);
    if extract_root.is_symlink() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "symlinked artifact extraction root",
        ));
    }
    let bundle_path = extract_root.join(&spec.framework_rel_path);
    if !bundle_path.join("Info.plist").is_file() {
        extract_tar_gz_into_root(archive_path, &extract_root, &spec.name, progress)?;
    }
    let bundle_path = resolve_extracted_bundle(spec, &extract_root)?;
    Ok((bundle_path, sha256_hex))
}

fn resolve_extracted_bundle(
    spec: &MavenArtifactSpec,
    extract_root: &Path,
) -> Result<PathBuf, XdevError> {
    let bundle_path = extract_root.join(&spec.framework_rel_path);
    if !bundle_path.join("Info.plist").is_file() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "expected XCFramework Info.plist missing after extracting {}",
                bundle_path.display()
            ),
        ));
    }
    let info = bundle_path.join("Info.plist");
    let real = fs::canonicalize(&info).map_err(|err| XdevError::io(&info, &err))?;
    let root = fs::canonicalize(extract_root).map_err(|err| XdevError::io(extract_root, &err))?;
    ensure_within_staging(&root, &real, &spec.framework_rel_path)?;
    Ok(bundle_path)
}

/// Safely extracts a `.tar.gz` archive into an atomic staging directory before renaming into
/// `dest_dir`, rejecting absolute paths, `..` traversal, hardlinks, device nodes, and escaping symlinks.
///
/// # Errors
///
/// Returns [`XdevError`] when archive entries violate safety bounds or extraction fails.
pub fn extract_tar_gz_safely(archive_path: &Path, dest_dir: &Path) -> Result<(), XdevError> {
    extract_tar_gz_safely_with_progress(archive_path, dest_dir, "extract", true)
}

/// Progress-controlled variant of [`extract_tar_gz_safely`] emitting extraction updates under `label`.
///
/// # Errors
///
/// Returns [`XdevError`] when archive entries violate safety bounds or extraction fails.
pub fn extract_tar_gz_safely_with_progress(
    archive_path: &Path,
    dest_dir: &Path,
    label: &str,
    emit_progress: bool,
) -> Result<(), XdevError> {
    let mut stderr = std::io::stderr();
    let mut progress: Option<&mut dyn Write> = emit_progress.then_some(&mut stderr);
    extract_tar_gz_into_root(archive_path, dest_dir, label, &mut progress)
}

fn extract_tar_gz_into_root(
    archive_path: &Path,
    dest_dir: &Path,
    label: &str,
    progress: &mut Option<&mut dyn Write>,
) -> Result<(), XdevError> {
    let parent = dest_dir.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;

    let staging_dir = staging_path(dest_dir);
    fs::create_dir(&staging_dir).map_err(|err| XdevError::io(&staging_dir, &err))?;

    let extract_res = extract_into_staging(archive_path, &staging_dir, label, progress);
    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&staging_dir).ok();
        return Err(err);
    }

    if dest_dir.exists() {
        fs::remove_dir_all(dest_dir).map_err(|err| {
            let _ = fs::remove_dir_all(&staging_dir).ok();
            XdevError::io(dest_dir, &err)
        })?;
    }
    fs::rename(&staging_dir, dest_dir).map_err(|err| {
        let _ = fs::remove_dir_all(&staging_dir).ok();
        XdevError::io(dest_dir, &err)
    })?;
    Ok(())
}

fn extract_into_staging(
    archive_path: &Path,
    staging_dir: &Path,
    label: &str,
    progress: &mut Option<&mut dyn Write>,
) -> Result<(), XdevError> {
    let canonical_dest =
        fs::canonicalize(staging_dir).map_err(|err| XdevError::io(staging_dir, &err))?;
    let file = File::open(archive_path).map_err(|err| XdevError::io(archive_path, &err))?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|err| XdevError::io(archive_path, &err))?;

    let name = archive_display_name(archive_path);
    if progress.is_some() {
        emit_progress_line(progress, &format!("[{label}] extracting {name}..."));
    }
    let mut last_report = Instant::now();
    let mut entry_count: usize = 0;
    let mut total_bytes: u64 = 0;
    for raw_entry in entries {
        entry_count = entry_count.saturating_add(1);
        if entry_count > ARTIFACT_ENTRIES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("archive exceeds {ARTIFACT_ENTRIES_MAX} entries"),
            ));
        }
        let mut entry = raw_entry.map_err(|err| XdevError::io(archive_path, &err))?;
        unpack_validated_entry(&mut entry, archive_path, &canonical_dest, &mut total_bytes)?;
        if progress.is_some()
            && entry_count.is_multiple_of(EXTRACT_PROGRESS_ENTRY_STEP)
            && last_report.elapsed() >= PROGRESS_REPORT_INTERVAL
        {
            emit_progress_line(
                progress,
                &format!(
                    "[{label}] extracting {name}: {entry_count} entries ({})...",
                    format_mib_tenths(total_bytes)
                ),
            );
            last_report = Instant::now();
        }
    }
    if progress.is_some() {
        emit_progress_line(
            progress,
            &format!(
                "[{label}] extracted {name} ({entry_count} entries, {})",
                format_mib_tenths(total_bytes)
            ),
        );
    }
    Ok(())
}

fn unpack_validated_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    archive_path: &Path,
    canonical_dest: &Path,
    total_bytes: &mut u64,
) -> Result<(), XdevError> {
    let entry_type = entry.header().entry_type();
    if is_disallowed_entry_type(entry_type) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("archive contains disallowed entry type: {entry_type:?}"),
        ));
    }
    let rel_path = entry
        .path()
        .map_err(|err| XdevError::io(archive_path, &err))?
        .into_owned();
    validate_relative_archive_path(&rel_path)?;

    *total_bytes = total_bytes.saturating_add(entry.size());
    if *total_bytes > ARTIFACT_EXTRACT_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("archive uncompressed bytes exceed {ARTIFACT_EXTRACT_BYTES_MAX}"),
        ));
    }

    if entry_type.is_dir() {
        let real_dir = ensure_real_dir_chain(canonical_dest, &rel_path)?;
        return ensure_within_staging(canonical_dest, &real_dir, &rel_path);
    }

    let real_parent = match rel_path.parent() {
        Some(parent_rel) if !parent_rel.as_os_str().is_empty() => {
            ensure_real_dir_chain(canonical_dest, parent_rel)?
        }
        _ => canonical_dest.to_path_buf(),
    };
    ensure_within_staging(canonical_dest, &real_parent, &rel_path)?;

    let file_name = rel_path.file_name().ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("archive entry missing file name: {}", rel_path.display()),
        )
    })?;
    let target_path = real_parent.join(file_name);
    let link_opt = entry
        .link_name()
        .map_err(|err| XdevError::io(archive_path, &err))?
        .map(std::borrow::Cow::into_owned);

    if entry_type.is_hard_link() {
        let Some(link_target) = link_opt else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("archive hardlink missing target: {}", rel_path.display()),
            ));
        };
        return materialize_internal_hardlink(
            canonical_dest,
            &rel_path,
            &link_target,
            &target_path,
            total_bytes,
        );
    }

    if let Some(link_target) = link_opt {
        validate_symlink_target(canonical_dest, &real_parent, &rel_path, &link_target)?;
    }
    if fs::symlink_metadata(&target_path).is_ok() {
        let _ = fs::remove_file(&target_path).ok();
    }
    entry
        .unpack(&target_path)
        .map_err(|err| XdevError::io(&target_path, &err))?;
    Ok(())
}

fn validate_artifact_spec(spec: &MavenArtifactSpec) -> Result<(), XdevError> {
    validate_relative_archive_path(&spec.framework_rel_path)?;
    let valid_token = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && !s.contains("..")
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
    };
    if !valid_token(&spec.name) || !valid_token(&spec.version) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "invalid Maven artifact name/version token",
        ));
    }
    Ok(())
}

fn cache_archive_stem(
    spec: &MavenArtifactSpec,
    flavor: &str,
    policy: &ArtifactFetchPolicy,
) -> String {
    if let Some(base) = policy.maven_base_url.as_deref() {
        let mut hasher = Sha256::new();
        hasher.update(base.trim_end_matches('/').as_bytes());
        let hex = hex_lower(&hasher.finalize());
        let tag = hex.get(..8).unwrap_or(&hex);
        format!("{}-{}-{flavor}-{tag}", spec.name, spec.version)
    } else {
        format!("{}-{}-{flavor}", spec.name, spec.version)
    }
}

fn read_recorded_digest(sha_sidecar: &Path) -> Result<Option<String>, XdevError> {
    if !sha_sidecar.is_file() {
        return Ok(None);
    }
    if sha_sidecar.is_symlink() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "symlinked artifact digest",
        ));
    }
    let raw = read_small_file(sha_sidecar)?;
    let trimmed = raw.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

fn verify_cached_or_upstream_archive(
    spec: &MavenArtifactSpec,
    archive_path: &Path,
    sha_sidecar: &Path,
    policy: &ArtifactFetchPolicy,
) -> Result<String, XdevError> {
    let sha256_hex = hash_file_streaming(archive_path)?;
    if let Some(recorded) = read_recorded_digest(sha_sidecar)? {
        if recorded != sha256_hex {
            let path_display = archive_path.display();
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("cached archive checksum mismatch for {path_display}"),
            ));
        }
        return Ok(sha256_hex);
    }

    if policy.offline {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "cached archive missing verified .sha256 sidecar in offline mode: {}",
                archive_path.display()
            ),
        ));
    }
    let http = ArtifactHttp::new(HttpTimings::DEFAULT);
    let expected = fetch_expected_digest(&http, &spec.url)?;
    verify_digest_or_cleanup(archive_path, &expected)?;
    write_digest(sha_sidecar, &sha256_hex)?;
    Ok(sha256_hex)
}

fn ensure_real_dir_chain(canonical_dest: &Path, rel_dir: &Path) -> Result<PathBuf, XdevError> {
    let mut cur = canonical_dest.to_path_buf();
    for comp in rel_dir.components() {
        let seg = match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => seg,
            _ => {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("unsafe tar directory component in {}", rel_dir.display()),
                ));
            }
        };
        cur.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!(
                        "archive path traverses symlinked directory: {}",
                        rel_dir.display()
                    ),
                ));
            }
            if !meta.is_dir() {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!(
                        "archive parent component is not a directory: {}",
                        rel_dir.display()
                    ),
                ));
            }
        } else {
            fs::create_dir(&cur).map_err(|err| XdevError::io(&cur, &err))?;
        }
    }
    fs::canonicalize(&cur).map_err(|err| XdevError::io(&cur, &err))
}

fn is_disallowed_entry_type(kind: EntryType) -> bool {
    kind.is_block_special() || kind.is_character_special() || kind.is_fifo()
}

fn materialize_internal_hardlink(
    canonical_dest: &Path,
    rel_path: &Path,
    link_target: &Path,
    target_path: &Path,
    total_bytes: &mut u64,
) -> Result<(), XdevError> {
    validate_relative_archive_path(link_target)?;
    let real_target = resolve_real_regular_target(canonical_dest, rel_path, link_target)?;
    let meta =
        fs::symlink_metadata(&real_target).map_err(|err| XdevError::io(&real_target, &err))?;
    *total_bytes = total_bytes.saturating_add(meta.len());
    if *total_bytes > ARTIFACT_EXTRACT_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("archive uncompressed bytes exceed {ARTIFACT_EXTRACT_BYTES_MAX}"),
        ));
    }
    if fs::symlink_metadata(target_path).is_ok() {
        let _ = fs::remove_file(target_path).ok();
    }
    fs::copy(&real_target, target_path).map_err(|err| XdevError::io(target_path, &err))?;
    Ok(())
}

fn resolve_real_regular_target(
    canonical_dest: &Path,
    rel_path: &Path,
    link_target: &Path,
) -> Result<PathBuf, XdevError> {
    let mut cur = canonical_dest.to_path_buf();
    let mut comps = link_target.components().peekable();
    let mut saw_normal = false;
    while let Some(comp) = comps.next() {
        let seg = match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                saw_normal = true;
                seg
            }
            _ => {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("unsafe tar hardlink target: {}", link_target.display()),
                ));
            }
        };
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur).map_err(|_| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "archive hardlink {} points to missing target {}",
                    rel_path.display(),
                    link_target.display()
                ),
            )
        })?;
        let ok = if comps.peek().is_some() {
            meta.is_dir() && !meta.file_type().is_symlink()
        } else {
            meta.file_type().is_file()
        };
        if !ok {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "archive hardlink {} traverses non-dir or non-regular target {}",
                    rel_path.display(),
                    link_target.display()
                ),
            ));
        }
    }
    if !saw_normal {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("archive hardlink {} has empty target", rel_path.display()),
        ));
    }
    let real_target = fs::canonicalize(&cur).map_err(|err| XdevError::io(&cur, &err))?;
    ensure_within_staging(canonical_dest, &real_target, rel_path)?;
    Ok(real_target)
}

fn ensure_within_staging(
    canonical_dest: &Path,
    real_path: &Path,
    rel_path: &Path,
) -> Result<(), XdevError> {
    if !real_path.starts_with(canonical_dest) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "archive path escapes staging root through symlink: {}",
                rel_path.display()
            ),
        ));
    }
    Ok(())
}

/// Computes the lowercase hex SHA-256 digest of a file using a fixed streaming buffer.
///
/// # Errors
///
/// Returns [`XdevError`] if opening or reading `path` fails.
pub fn hash_file_streaming(path: &Path) -> Result<String, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES].into_boxed_slice();
    loop {
        let read =
            retry_interrupted(|| file.read(&mut buf)).map_err(|err| XdevError::io(path, &err))?;
        if read == 0 {
            break;
        }
        if let Some(slice) = buf.get(..read) {
            hasher.update(slice);
        }
    }
    Ok(hex_lower(&hasher.finalize()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpectedDigest {
    Sha256(String),
    Sha1(String),
}

enum DigestOutcome {
    Body(Vec<u8>),
    Missing,
    Retryable(XdevError),
    Fatal(XdevError),
}

pub(crate) enum DownloadError {
    ResetPartial,
    Retryable(XdevError),
    Fatal(XdevError),
}

struct StreamDigests {
    sha256: String,
    sha1: Option<String>,
}

struct StreamDigester {
    sha256: Sha256,
    sha1: Option<Sha1Hasher>,
}

impl StreamDigester {
    fn new(needs_sha1: bool) -> Self {
        Self {
            sha256: Sha256::new(),
            sha1: needs_sha1.then(Sha1Hasher::new),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.sha256.update(bytes);
        if let Some(sha1) = &mut self.sha1 {
            sha1.update(bytes);
        }
    }

    fn finalize(self) -> StreamDigests {
        StreamDigests {
            sha256: hex_lower(&self.sha256.finalize()),
            sha1: self.sha1.map(Sha1Hasher::finalize),
        }
    }
}

fn hash_file_single_pass(path: &Path, needs_sha1: bool) -> Result<StreamDigests, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let mut digester = StreamDigester::new(needs_sha1);
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES].into_boxed_slice();
    loop {
        let read =
            retry_interrupted(|| file.read(&mut buf)).map_err(|err| XdevError::io(path, &err))?;
        if read == 0 {
            break;
        }
        if let Some(slice) = buf.get(..read) {
            digester.update(slice);
        }
    }
    Ok(digester.finalize())
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Waiting times of the artifact HTTP client. Tests shorten them.
#[derive(Debug, Clone, Copy)]
struct HttpTimings {
    /// Longest wait for a TCP and TLS connection.
    connect: Duration,
    /// Longest wait for response headers once the request is sent.
    response: Duration,
    /// Longest silence within a response body. A slow body may take any total time.
    body_idle: Duration,
    /// Pause after the first failed attempt. Each further failure triples it.
    retry_delay: Duration,
    /// Checksum retries stop after this time, so a dead host is reported soon.
    digest_window: Duration,
}

impl HttpTimings {
    const DEFAULT: Self = Self {
        connect: Duration::from_secs(30),
        response: HTTP_IDLE_TIMEOUT,
        body_idle: HTTP_IDLE_TIMEOUT,
        retry_delay: RETRY_DELAY,
        digest_window: Duration::from_secs(45),
    };
}

/// HTTP agent and retry pacing shared by the requests of one artifact.
struct ArtifactHttp {
    agent: ureq::Agent,
    timings: HttpTimings,
}

impl ArtifactHttp {
    fn new(timings: HttpTimings) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(timings.connect))
            // For a request without a body, ureq also applies this limit to the wait for
            // response headers. `timeout_recv_response` would do that too, but ureq keeps
            // enforcing it while the body arrives, which cuts off slow downloads.
            .timeout_send_request(Some(timings.response))
            // ureq restarts this limit on every read.
            .timeout_recv_body(Some(timings.body_idle))
            .build();
        Self {
            agent: config.into(),
            timings,
        }
    }
}

pub(crate) const RETRY_DELAY: Duration = Duration::from_millis(200);

/// Waits 0.2, 0.6, 1.8, 5.4, then 16.2 seconds by default.
fn pause_before_retry(delay: Duration, failures: u32) {
    let factor = 3u32.saturating_pow(failures.saturating_sub(1).min(4));
    std::thread::sleep(delay.saturating_mul(factor));
}

pub(crate) fn is_transient_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}

fn download_and_verify(
    url: &str,
    final_path: &Path,
    label: &str,
    progress: &mut Option<&mut dyn Write>,
) -> Result<String, XdevError> {
    let http = ArtifactHttp::new(HttpTimings::DEFAULT);
    download_and_verify_with(&http, url, final_path, label, progress)
}

fn download_and_verify_with(
    http: &ArtifactHttp,
    url: &str,
    final_path: &Path,
    label: &str,
    progress: &mut Option<&mut dyn Write>,
) -> Result<String, XdevError> {
    let expected = fetch_expected_digest(http, url)?;
    let needs_sha1 = matches!(expected, ExpectedDigest::Sha1(_));
    let part_path = append_suffix(final_path, ".part");
    let streamed_digests = download_with_resume_loop(
        http,
        url,
        final_path,
        &part_path,
        label,
        needs_sha1,
        progress,
        PROGRESS_REPORT_INTERVAL,
    )?;
    if progress.is_some() {
        let name = archive_display_name(final_path);
        emit_progress_line(
            progress,
            &format!("[{label}] verifying SHA-256 for {name}..."),
        );
    }
    let sha256_hex = match streamed_digests {
        Some(digests) => verify_streamed_digests_or_cleanup(&part_path, &expected, digests)?,
        None => verify_resume_single_pass_or_cleanup(&part_path, &expected)?,
    };
    let sha_sidecar = append_suffix(final_path, ".sha256");
    write_digest(&sha_sidecar, &sha256_hex)?;
    fs::rename(&part_path, final_path).map_err(|err| XdevError::io(final_path, &err))?;
    Ok(sha256_hex)
}

fn fetch_expected_digest(http: &ArtifactHttp, url: &str) -> Result<ExpectedDigest, XdevError> {
    if let Some(hex) = try_fetch_digest_sidecar(http, &format!("{url}.sha256"), 64)? {
        return Ok(ExpectedDigest::Sha256(hex));
    }
    if let Some(hex) = try_fetch_digest_sidecar(http, &format!("{url}.sha1"), 40)? {
        return Ok(ExpectedDigest::Sha1(hex));
    }
    Err(XdevError::new(
        ErrorCode::InvalidManifest,
        "upstream artifact lacks both .sha256 and .sha1 checksums",
    ))
}

/// Fetches one checksum sidecar, retrying transient failures. `None` means HTTP 404.
fn try_fetch_digest_sidecar(
    http: &ArtifactHttp,
    digest_url: &str,
    expected_hex_len: usize,
) -> Result<Option<String>, XdevError> {
    let started = Instant::now();
    let mut last_error = XdevError::new(ErrorCode::IoError, "artifact checksum fetch failed");
    for attempt in 1..=DIGEST_ATTEMPTS_MAX {
        match fetch_digest_once(&http.agent, digest_url) {
            DigestOutcome::Body(raw) => return parse_digest_body(&raw, expected_hex_len).map(Some),
            DigestOutcome::Missing => return Ok(None),
            DigestOutcome::Fatal(err) => return Err(err),
            DigestOutcome::Retryable(err) => last_error = err,
        }
        if started.elapsed() >= http.timings.digest_window {
            break;
        }
        if attempt < DIGEST_ATTEMPTS_MAX {
            pause_before_retry(http.timings.retry_delay, attempt);
        }
    }
    Err(last_error)
}

fn fetch_digest_once(agent: &ureq::Agent, digest_url: &str) -> DigestOutcome {
    let response = match agent.get(digest_url).call() {
        Ok(response) => response,
        Err(err) => {
            let failure = XdevError::new(ErrorCode::IoError, "artifact checksum fetch failed");
            return match err {
                ureq::Error::Io(_)
                | ureq::Error::Timeout(_)
                | ureq::Error::HostNotFound
                | ureq::Error::ConnectionFailed => DigestOutcome::Retryable(failure),
                _ => DigestOutcome::Fatal(failure),
            };
        }
    };
    let status = response.status().as_u16();
    if status == 404 {
        return DigestOutcome::Missing;
    }
    if status != 200 {
        let failure = XdevError::new(ErrorCode::IoError, format!("checksum fetch HTTP {status}"));
        return if is_transient_status(status) {
            DigestOutcome::Retryable(failure)
        } else {
            DigestOutcome::Fatal(failure)
        };
    }
    let mut raw = Vec::new();
    let read = response
        .into_body()
        .into_reader()
        .take(DIGEST_RESPONSE_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut raw);
    match read {
        Ok(_) => DigestOutcome::Body(raw),
        Err(err) => DigestOutcome::Retryable(XdevError::new(
            ErrorCode::IoError,
            format!("checksum read failed: {err}"),
        )),
    }
}

fn parse_digest_body(raw: &[u8], expected_hex_len: usize) -> Result<String, XdevError> {
    if u64::try_from(raw.len()).unwrap_or(u64::MAX) > DIGEST_RESPONSE_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "oversized checksum response",
        ));
    }
    let text = String::from_utf8_lossy(raw);
    let token = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if token.len() == expected_hex_len && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(token);
    }
    Err(XdevError::new(
        ErrorCode::InvalidManifest,
        "malformed artifact digest body",
    ))
}

fn verify_streamed_digests_or_cleanup(
    part_path: &Path,
    expected: &ExpectedDigest,
    digests: StreamDigests,
) -> Result<String, XdevError> {
    let (algo, want, got) = match expected {
        ExpectedDigest::Sha256(w) => ("sha256", w.as_str(), digests.sha256.as_str()),
        ExpectedDigest::Sha1(w) => ("sha1", w.as_str(), digests.sha1.as_deref().unwrap_or("")),
    };
    if got != want {
        drop(fs::remove_file(part_path));
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "{algo} checksum mismatch for {}: expected {want}, got {got}",
                part_path.display()
            ),
        ));
    }
    Ok(digests.sha256)
}

fn verify_resume_single_pass_or_cleanup(
    part_path: &Path,
    expected: &ExpectedDigest,
) -> Result<String, XdevError> {
    let needs_sha1 = matches!(expected, ExpectedDigest::Sha1(_));
    let digests = hash_file_single_pass(part_path, needs_sha1)?;
    verify_streamed_digests_or_cleanup(part_path, expected, digests)
}

fn verify_digest_or_cleanup(part_path: &Path, expected: &ExpectedDigest) -> Result<(), XdevError> {
    let (algo, want, got) = match expected {
        ExpectedDigest::Sha256(w) => ("sha256", w.as_str(), hash_file_streaming(part_path)?),
        ExpectedDigest::Sha1(w) => ("sha1", w.as_str(), sha1_file_streaming(part_path)?),
    };
    if got != want {
        drop(fs::remove_file(part_path));
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "{algo} checksum mismatch for {}: expected {want}, got {got}",
                part_path.display()
            ),
        ));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "orchestrates HTTP resume loop with single-pass digest configuration and progress sink"
)]
fn download_with_resume_loop(
    http: &ArtifactHttp,
    url: &str,
    final_path: &Path,
    part_path: &Path,
    label: &str,
    needs_sha1: bool,
    progress: &mut Option<&mut dyn Write>,
    report_interval: Duration,
) -> Result<Option<StreamDigests>, XdevError> {
    let display_name = archive_display_name(final_path);
    retry_download(
        partial_file_bytes(part_path),
        http.timings.retry_delay,
        |bytes| {
            let existing_bytes = partial_file_bytes(part_path);
            if existing_bytes > ARTIFACT_ARCHIVE_BYTES_MAX {
                drop(fs::remove_file(part_path));
                return Err(DownloadError::Fatal(XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    format!("partial download exceeds {ARTIFACT_ARCHIVE_BYTES_MAX} bytes"),
                )));
            }
            let result = download_once(
                &http.agent,
                url,
                part_path,
                existing_bytes,
                &display_name,
                label,
                needs_sha1,
                progress,
                report_interval,
            );
            match &result {
                Err(DownloadError::ResetPartial) => drop(fs::remove_file(part_path)),
                Err(DownloadError::Retryable(_)) => *bytes = partial_file_bytes(part_path),
                _ => {}
            }
            result
        },
    )
}

/// The attempt reports the retained prefix length. Repeated bytes after a restart
/// do not count as progress. A rejected Range permits one fresh start.
pub(crate) fn retry_download<T>(
    initial_bytes: u64,
    delay: Duration,
    mut attempt: impl FnMut(&mut u64) -> Result<T, DownloadError>,
) -> Result<T, XdevError> {
    let mut last_error = String::new();
    let mut reset_used = false;
    let mut failures: u32 = 0;
    let mut bytes = initial_bytes;
    let mut bytes_max = bytes;
    for _ in 0..DOWNLOAD_ATTEMPTS_MAX {
        match attempt(&mut bytes) {
            Ok(value) => return Ok(value),
            Err(DownloadError::ResetPartial) if !reset_used => {
                reset_used = true;
                bytes = 0;
                bytes_max = 0;
            }
            Err(DownloadError::ResetPartial) => {
                return Err(XdevError::new(
                    ErrorCode::IoError,
                    "HTTP 416 persisted after clearing partial download",
                ));
            }
            Err(DownloadError::Fatal(err)) => return Err(err),
            Err(DownloadError::Retryable(err)) => {
                err.message().clone_into(&mut last_error);
                if bytes > bytes_max {
                    bytes_max = bytes;
                    failures = 0;
                }
                failures = failures.saturating_add(1);
                if failures >= DOWNLOAD_FAILURES_MAX {
                    break;
                }
                pause_before_retry(delay, failures);
            }
        }
    }
    Err(XdevError::new(
        ErrorCode::IoError,
        format!("download failed after repeated attempts: {last_error}"),
    ))
}

fn partial_file_bytes(part_path: &Path) -> u64 {
    fs::metadata(part_path).map_or(0, |meta| meta.len())
}

#[expect(
    clippy::too_many_arguments,
    reason = "single HTTP range attempt carrying progress sink, archive metadata, and optional sha1 digester"
)]
fn download_once(
    agent: &ureq::Agent,
    url: &str,
    part_path: &Path,
    existing_bytes: u64,
    display_name: &str,
    label: &str,
    needs_sha1: bool,
    progress: &mut Option<&mut dyn Write>,
    report_interval: Duration,
) -> Result<Option<StreamDigests>, DownloadError> {
    let (response, expected_len) = request_archive(agent.get(url), existing_bytes)?;
    let resuming = response.status().as_u16() == 206 && existing_bytes > 0;
    let ctx = DownloadStreamContext {
        part_path,
        existing_bytes,
        resuming,
        expected_len,
        display_name,
        label,
        report_interval,
        needs_sha1,
    };
    match stream_response_body(response, &ctx, progress) {
        Ok(digests) => Ok(digests),
        Err(err) if err.code() == ErrorCode::ManifestTooLarge => Err(DownloadError::Fatal(err)),
        Err(err) => Err(DownloadError::Retryable(err)),
    }
}

/// Apply the same HTTP status and range checks to framework and remote cache GETs.
pub(crate) fn request_archive(
    mut req: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
    existing_bytes: u64,
) -> Result<(ureq::http::Response<ureq::Body>, Option<u64>), DownloadError> {
    if existing_bytes > 0 {
        req = req.header("Range", &format!("bytes={existing_bytes}-"));
    }
    let Ok(response) = req.call() else {
        return Err(DownloadError::Retryable(XdevError::new(
            ErrorCode::IoError,
            "artifact HTTP request failed",
        )));
    };
    let status = response.status().as_u16();
    if status == 416 && existing_bytes > 0 {
        return Err(DownloadError::ResetPartial);
    }
    if matches!(status, 401 | 403 | 404) {
        return Err(DownloadError::Fatal(XdevError::new(
            ErrorCode::IoError,
            format!("HTTP {status}"),
        )));
    }
    if is_transient_status(status) {
        return Err(DownloadError::Retryable(XdevError::new(
            ErrorCode::IoError,
            format!("transient HTTP {status}"),
        )));
    }
    if status != 200 && status != 206 {
        return Err(DownloadError::Fatal(XdevError::new(
            ErrorCode::IoError,
            format!("unexpected HTTP {status}"),
        )));
    }

    let header_len = response
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let content_range = response
        .headers()
        .get("Content-Range")
        .and_then(|v| v.to_str().ok());
    let expected_len =
        resolve_download_expected_len(status, existing_bytes, header_len, content_range)?;
    Ok((response, expected_len))
}

fn resolve_download_expected_len(
    status: u16,
    existing_bytes: u64,
    header_len: Option<u64>,
    content_range: Option<&str>,
) -> Result<Option<u64>, DownloadError> {
    if status != 206 {
        return Ok(header_len);
    }
    let Some((start, end, total)) = content_range.and_then(parse_content_range) else {
        return Err(DownloadError::Fatal(XdevError::new(
            ErrorCode::InvalidManifest,
            "server HTTP 206 returned invalid Content-Range",
        )));
    };
    let range_len = end.saturating_sub(start).saturating_add(1);
    let range_ok = start == existing_bytes
        && end.saturating_add(1) == total
        && header_len.is_none_or(|cl| cl == range_len);
    if !range_ok {
        return Err(DownloadError::Fatal(XdevError::new(
            ErrorCode::InvalidManifest,
            "server HTTP 206 returned mismatched Content-Range",
        )));
    }
    Ok(Some(range_len))
}

fn parse_content_range(header: &str) -> Option<(u64, u64, u64)> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let total = total_part.trim().parse::<u64>().ok()?;
    let (start_str, end_str) = range_part.split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    (start <= end && end < total && total <= ARTIFACT_ARCHIVE_BYTES_MAX)
        .then_some((start, end, total))
}

struct DownloadStreamContext<'a> {
    part_path: &'a Path,
    existing_bytes: u64,
    resuming: bool,
    expected_len: Option<u64>,
    display_name: &'a str,
    label: &'a str,
    report_interval: Duration,
    needs_sha1: bool,
}

fn emit_download_start(
    ctx: &DownloadStreamContext<'_>,
    total_bytes: Option<u64>,
    progress: &mut Option<&mut dyn Write>,
) {
    if progress.is_none() {
        return;
    }
    match (ctx.resuming, total_bytes) {
        (true, Some(total)) => emit_progress_line(
            progress,
            &format!(
                "[{}] resuming {} ({} / {})...",
                ctx.label,
                ctx.display_name,
                format_mib_tenths(ctx.existing_bytes),
                format_mib_tenths(total)
            ),
        ),
        (true, None) => emit_progress_line(
            progress,
            &format!(
                "[{}] resuming {} from {}...",
                ctx.label,
                ctx.display_name,
                format_mib_tenths(ctx.existing_bytes)
            ),
        ),
        (false, Some(total)) => emit_progress_line(
            progress,
            &format!(
                "[{}] downloading {} ({})...",
                ctx.label,
                ctx.display_name,
                format_mib_tenths(total)
            ),
        ),
        (false, None) => emit_progress_line(
            progress,
            &format!("[{}] downloading {}...", ctx.label, ctx.display_name),
        ),
    }
}

fn format_download_progress(
    label: &str,
    written: u64,
    total_bytes: Option<u64>,
    received: u64,
    elapsed: Duration,
) -> String {
    let speed = format_speed_mib_per_sec(received, elapsed);
    if let Some(total) = total_bytes.filter(|t| *t > 0) {
        let pct = u128::from(written).saturating_mul(100) / u128::from(total);
        format!(
            "[{label}] {} / {} ({}%, {speed})",
            format_mib_tenths(written),
            format_mib_tenths(total),
            pct.min(100)
        )
    } else {
        format!(
            "[{label}] {} downloaded ({speed})",
            format_mib_tenths(written)
        )
    }
}

fn emit_download_tick(
    progress: &mut Option<&mut dyn Write>,
    label: &str,
    written: u64,
    total_bytes: Option<u64>,
    received: u64,
    elapsed: Duration,
) {
    if progress.is_some() {
        let msg = format_download_progress(label, written, total_bytes, received, elapsed);
        emit_progress_line(progress, &msg);
    }
}

fn stream_response_body(
    response: ureq::http::Response<ureq::Body>,
    ctx: &DownloadStreamContext<'_>,
    progress: &mut Option<&mut dyn Write>,
) -> Result<Option<StreamDigests>, XdevError> {
    let written: u64 = if ctx.resuming { ctx.existing_bytes } else { 0 };
    if let Some(len) = ctx.expected_len
        && written.saturating_add(len) > ARTIFACT_ARCHIVE_BYTES_MAX
    {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("Content-Length exceeds {ARTIFACT_ARCHIVE_BYTES_MAX} bytes"),
        ));
    }

    let total_bytes = ctx.expected_len.map(|len| written.saturating_add(len));
    let mut file = open_cache_file(
        ctx.part_path,
        OFlags::CREATE | OFlags::WRONLY | OFlags::APPEND,
    )?;
    if !ctx.resuming {
        file.set_len(0)
            .map_err(|err| XdevError::io(ctx.part_path, &err))?;
    }

    let mut digester = (!ctx.resuming).then(|| StreamDigester::new(ctx.needs_sha1));
    let (received, elapsed) = copy_response_chunks(
        response,
        ctx,
        &mut file,
        written,
        total_bytes,
        digester.as_mut(),
        progress,
    )?;
    if let Some(want_len) = ctx.expected_len
        && received != want_len
    {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("truncated HTTP body: expected {want_len} bytes, got {received}"),
        ));
    }
    let final_written = written.saturating_add(received);
    emit_download_tick(
        progress,
        ctx.label,
        final_written,
        total_bytes,
        received,
        elapsed,
    );
    retry_interrupted(|| file.sync_all()).map_err(|err| XdevError::io(ctx.part_path, &err))?;
    Ok(digester.map(StreamDigester::finalize))
}

fn copy_response_chunks(
    response: ureq::http::Response<ureq::Body>,
    ctx: &DownloadStreamContext<'_>,
    file: &mut File,
    initial_written: u64,
    total_bytes: Option<u64>,
    mut digester: Option<&mut StreamDigester>,
    progress: &mut Option<&mut dyn Write>,
) -> Result<(u64, Duration), XdevError> {
    emit_download_start(ctx, total_bytes, progress);
    let started = Instant::now();
    let mut last_report = started;
    let mut received: u64 = 0;
    let mut written = initial_written;
    let mut reader = response.into_body().into_reader();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES].into_boxed_slice();
    loop {
        let read = retry_interrupted(|| reader.read(&mut buf))
            .map_err(|err| XdevError::new(ErrorCode::IoError, format!("HTTP read error: {err}")))?;
        if read == 0 {
            break;
        }
        let chunk_u64 = u64::try_from(read).unwrap_or(u64::MAX);
        received = received.saturating_add(chunk_u64);
        written = written.saturating_add(chunk_u64);
        if written > ARTIFACT_ARCHIVE_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("download exceeded {ARTIFACT_ARCHIVE_BYTES_MAX} bytes"),
            ));
        }
        if let Some(slice) = buf.get(..read) {
            file.write_all(slice)
                .map_err(|err| XdevError::io(ctx.part_path, &err))?;
            if let Some(active) = digester.as_deref_mut() {
                active.update(slice);
            }
        }
        if progress.is_some() && last_report.elapsed() >= ctx.report_interval {
            emit_download_tick(
                progress,
                ctx.label,
                written,
                total_bytes,
                received,
                started.elapsed(),
            );
            last_report = Instant::now();
        }
    }
    Ok((received, started.elapsed()))
}

struct Sha1Hasher {
    state: [u32; 5],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Sha1Hasher {
    const fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xefcd_ab89,
                0x98ba_dcfe,
                0x1032_5476,
                0xc3d2_e1f0,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self
            .total_bytes
            .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        while !data.is_empty() {
            if self.block_len == 0
                && data.len() >= 64
                && let (Some(head), Some(rest)) = (data.get(..64), data.get(64..))
                && let Ok(arr) = <[u8; 64]>::try_from(head)
            {
                sha1_compress(&mut self.state, &arr);
                data = rest;
                continue;
            }
            let space = 64usize.saturating_sub(self.block_len);
            let take = space.min(data.len());
            if let (Some(dst), Some(src)) = (
                self.block.get_mut(self.block_len..self.block_len + take),
                data.get(..take),
            ) {
                dst.copy_from_slice(src);
            }
            self.block_len = self.block_len.saturating_add(take);
            data = data.get(take..).unwrap_or(&[]);
            if self.block_len == 64 {
                sha1_compress(&mut self.state, &self.block);
                self.block_len = 0;
            }
        }
    }

    fn finalize(mut self) -> String {
        if let Some(slot) = self.block.get_mut(self.block_len) {
            *slot = 0x80;
        }
        self.block_len += 1;
        if self.block_len > 56 {
            for slot in self.block.get_mut(self.block_len..).unwrap_or(&mut []) {
                *slot = 0;
            }
            sha1_compress(&mut self.state, &self.block);
            self.block = [0u8; 64];
        } else {
            for slot in self.block.get_mut(self.block_len..56).unwrap_or(&mut []) {
                *slot = 0;
            }
        }
        let bit_len = self.total_bytes.saturating_mul(8).to_be_bytes();
        if let Some(tail) = self.block.get_mut(56..64) {
            tail.copy_from_slice(&bit_len);
        }
        sha1_compress(&mut self.state, &self.block);

        let mut digest = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            if let Some(chunk) = digest.get_mut(i * 4..i * 4 + 4) {
                chunk.copy_from_slice(&word.to_be_bytes());
            }
        }
        hex_lower(&digest)
    }
}

fn sha1_file_streaming(path: &Path) -> Result<String, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let mut hasher = Sha1Hasher::new();
    let mut io_buf = vec![0u8; STREAM_BUFFER_BYTES].into_boxed_slice();
    loop {
        let read = retry_interrupted(|| file.read(&mut io_buf))
            .map_err(|err| XdevError::io(path, &err))?;
        if read == 0 {
            break;
        }
        if let Some(slice) = io_buf.get(..read) {
            hasher.update(slice);
        }
    }
    Ok(hasher.finalize())
}

fn sha1_compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut words = [0u32; 80];
    for idx in 0..16 {
        let base = idx * 4;
        if let (Some(bytes), Some(slot)) = (block.get(base..base + 4), words.get_mut(idx))
            && let Ok(arr) = bytes.try_into()
        {
            *slot = u32::from_be_bytes(arr);
        }
    }
    for idx in 16..80 {
        let mixed = words.get(idx - 3).copied().unwrap_or(0)
            ^ words.get(idx - 8).copied().unwrap_or(0)
            ^ words.get(idx - 14).copied().unwrap_or(0)
            ^ words.get(idx - 16).copied().unwrap_or(0);
        if let Some(slot) = words.get_mut(idx) {
            *slot = mixed.rotate_left(1);
        }
    }
    let (mut reg_a, mut reg_b, mut reg_c, mut reg_d, mut reg_e) =
        (state[0], state[1], state[2], state[3], state[4]);
    for (idx, &word) in words.iter().enumerate() {
        let (fn_val, round_k) = match idx {
            0..=19 => ((reg_b & reg_c) | ((!reg_b) & reg_d), 0x5a82_7999u32),
            20..=39 => (reg_b ^ reg_c ^ reg_d, 0x6ed9_eba1u32),
            40..=59 => (
                (reg_b & reg_c) | (reg_b & reg_d) | (reg_c & reg_d),
                0x8f1b_bcdcu32,
            ),
            _ => (reg_b ^ reg_c ^ reg_d, 0xca62_c1d6u32),
        };
        let next_a = reg_a
            .rotate_left(5)
            .wrapping_add(fn_val)
            .wrapping_add(reg_e)
            .wrapping_add(round_k)
            .wrapping_add(word);
        reg_e = reg_d;
        reg_d = reg_c;
        reg_c = reg_b.rotate_left(30);
        reg_b = reg_a;
        reg_a = next_a;
    }
    state[0] = state[0].wrapping_add(reg_a);
    state[1] = state[1].wrapping_add(reg_b);
    state[2] = state[2].wrapping_add(reg_c);
    state[3] = state[3].wrapping_add(reg_d);
    state[4] = state[4].wrapping_add(reg_e);
}

fn validate_relative_archive_path(rel: &Path) -> Result<(), XdevError> {
    if rel.is_absolute() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("archive contains absolute entry path: {}", rel.display()),
        ));
    }
    for comp in rel.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "archive entry traverses outside target root: {}",
                    rel.display()
                ),
            ));
        }
    }
    Ok(())
}

fn validate_symlink_target(
    canonical_dest: &Path,
    real_parent: &Path,
    entry_rel: &Path,
    link_target: &Path,
) -> Result<(), XdevError> {
    if link_target.is_absolute() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "archive symlink {} points to absolute path {}",
                entry_rel.display(),
                link_target.display()
            ),
        ));
    }
    let parent_rel = real_parent.strip_prefix(canonical_dest).map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "archive parent escapes staging root: {}",
                entry_rel.display()
            ),
        )
    })?;
    // A normal component can be a forward reference to another symlink. A
    // subsequent parent step could then climb out despite the lexical depth.
    let mut saw_name = false;
    for component in link_target.components() {
        if component == Component::ParentDir && saw_name {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "unsafe parent step after archive symlink component",
            ));
        }
        saw_name |= matches!(component, Component::Normal(_));
    }
    let joined = parent_rel.join(link_target);
    let mut depth: i32 = 0;
    for comp in joined.components() {
        match comp {
            Component::Normal(_) => depth = depth.saturating_add(1),
            Component::ParentDir => {
                depth = depth.saturating_sub(1);
                if depth < 0 {
                    return Err(XdevError::new(
                        ErrorCode::InvalidManifest,
                        format!(
                            "archive symlink {} escapes extraction root via {}",
                            entry_rel.display(),
                            link_target.display()
                        ),
                    ));
                }
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!(
                        "archive symlink {} escapes {}",
                        entry_rel.display(),
                        canonical_dest.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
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
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::TempDir;

    use super::*;

    fn build_tar_gz(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let enc = GzEncoder::new(file, Compression::fast());
        let mut builder = tar::Builder::new(enc);
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(u64::try_from(data.len()).unwrap());
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, *name, *data).unwrap();
        }
        builder.finish().unwrap();
    }

    #[test]
    fn cache_writes_never_follow_symlinks_or_overwrite_hardlinks() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("untouched");
        fs::write(&target, b"original").unwrap();
        let part = dir.path().join("archive.part");
        symlink(&target, &part).unwrap();
        assert!(open_cache_file(&part, OFlags::CREATE | OFlags::WRONLY).is_err());
        let lock = dir.path().join("archive.lock");
        fs::hard_link(&target, &lock).unwrap();
        assert!(open_cache_file(&lock, OFlags::CREATE | OFlags::WRONLY).is_err());
        let digest = dir.path().join("archive.sha256");
        symlink(&target, &digest).unwrap();
        write_digest(&digest, "abc").unwrap();
        assert_eq!(fs::read(digest).unwrap(), b"abc\n");
        assert_eq!(fs::read(target).unwrap(), b"original");
    }

    #[test]
    fn rejects_oversize_sidecars_and_ambiguous_symlink_targets() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("checksum");
        fs::write(&path, vec![b'a'; 4097]).unwrap();
        assert_eq!(
            read_small_file(&path).unwrap_err().code(),
            ErrorCode::ManifestTooLarge
        );
        let result = validate_symlink_target(
            dir.path(),
            dir.path(),
            Path::new("escape"),
            Path::new("sub/alias/../../outside"),
        );
        assert_eq!(result.unwrap_err().code(), ErrorCode::InvalidManifest);
        assert!(resolve_download_expected_len(206, 2, Some(2), Some("bytes 2-3/8")).is_err());
    }

    #[test]
    fn mirror_credentials_do_not_escape_to_json_or_http_diagnostics() {
        let (base, server) = spawn_mock_http_server(|_| (403, vec![], Vec::new()), 1);
        let url = format!("{base}/archive?token=hidden");
        let mut spec = maven_artifact_urls("0.88.1", "1", BuildConfiguration::Debug).react_core;
        spec.url.clone_from(&url);
        assert!(!serde_json::to_string(&spec).unwrap().contains("hidden"));
        let err = try_fetch_digest_sidecar(&ArtifactHttp::new(HttpTimings::DEFAULT), &url, 64)
            .unwrap_err();
        assert!(err.message().contains("403"));
        assert!(!err.message().contains("hidden"));
        server.join().unwrap();
    }

    #[test]
    fn resolves_hermes_version_from_v1_properties_or_v0() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("sdks/hermes-engine")).unwrap();
        fs::write(
            dir.path().join("sdks/.hermesversion"),
            "hermes-2025-07-07-RNv0.81.0-abc\n",
        )
        .unwrap();
        assert_eq!(
            resolve_hermes_version(dir.path()).unwrap(),
            "hermes-2025-07-07-RNv0.81.0-abc"
        );

        fs::write(
            dir.path().join("sdks/hermes-engine/version.properties"),
            "HERMES_VERSION_NAME=260318099.0.5\n",
        )
        .unwrap();
        assert_eq!(resolve_hermes_version(dir.path()).unwrap(), "260318099.0.5");

        fs::write(
            dir.path().join("sdks/.hermesv1version"),
            "hermes-v250829098.0.6\n",
        )
        .unwrap();
        assert_eq!(resolve_hermes_version(dir.path()).unwrap(), "250829098.0.6");
    }

    #[test]
    fn builds_official_maven_urls_for_debug_and_release() {
        let debug = maven_artifact_urls("0.88.1", "260318099.0.5", BuildConfiguration::Debug);
        assert!(
            debug
                .react_core
                .url
                .ends_with("-reactnative-core-debug.tar.gz")
        );
        assert!(
            debug
                .hermes
                .url
                .contains("/com/facebook/hermes/hermes-ios/260318099.0.5/")
        );
        assert!(debug.hermes.url.ends_with("-hermes-ios-debug.tar.gz"));
        assert_eq!(
            debug.hermes.framework_rel_path,
            PathBuf::from("destroot/Library/Frameworks/universal/hermesvm.xcframework")
        );

        let v0 = maven_artifact_urls(
            "0.81.4",
            "hermes-2025-07-07-RNv0.81.0-abc",
            BuildConfiguration::Debug,
        );
        assert_eq!(v0.hermes.name, "hermes");
        assert_eq!(v0.hermes.version, "0.81.4");
        assert_eq!(
            v0.hermes.url,
            format!(
                "{MAVEN_CENTRAL_BASE_URL}/com/facebook/react/react-native-artifacts/0.81.4/react-native-artifacts-0.81.4-hermes-ios-debug.tar.gz"
            )
        );
        assert_eq!(
            v0.hermes.framework_rel_path,
            PathBuf::from("destroot/Library/Frameworks/universal/hermes.xcframework")
        );

        let release = maven_artifact_urls("0.88.1", "260318099.0.5", BuildConfiguration::Release);
        assert!(
            release
                .react_core
                .url
                .ends_with("-reactnative-core-release.tar.gz")
        );
    }

    #[test]
    fn extracts_valid_tar_gz_and_hashes_streaming() {
        let dir = TempDir::new().unwrap();
        let archive = dir.path().join("sample.tar.gz");
        build_tar_gz(&archive, &[("React.xcframework/Info.plist", b"<plist/>")]);

        let out = dir.path().join("out");
        extract_tar_gz_safely(&archive, &out).unwrap();
        assert_eq!(
            fs::read(out.join("React.xcframework/Info.plist")).unwrap(),
            b"<plist/>"
        );

        let digest = hash_file_streaming(&archive).unwrap();
        assert_eq!(digest.len(), 64);
    }

    #[test]
    fn rejects_symlink_and_path_traversal_entries() {
        assert_eq!(
            validate_relative_archive_path(Path::new("../escape.txt"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidManifest
        );
        assert_eq!(
            validate_relative_archive_path(Path::new("/etc/passwd"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidManifest
        );
        assert_eq!(
            validate_symlink_target(
                Path::new("/tmp/out"),
                Path::new("/tmp/out/a"),
                Path::new("a/link"),
                Path::new("../../outside")
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn blocks_chained_tar_symlink_while_allowing_framework_internal_symlinks() {
        let dir = TempDir::new().unwrap();
        let chained = dir.path().join("chained.tar.gz");
        {
            let file = File::create(&chained).unwrap();
            let enc = GzEncoder::new(file, Compression::fast());
            let mut builder = tar::Builder::new(enc);
            let mut h1 = tar::Header::new_gnu();
            h1.set_entry_type(EntryType::Symlink);
            h1.set_size(0);
            h1.set_mode(0o777);
            h1.set_link_name("..").unwrap();
            h1.set_cksum();
            builder.append_data(&mut h1, "a/b", &b""[..]).unwrap();
            let mut h2 = tar::Header::new_gnu();
            h2.set_entry_type(EntryType::Symlink);
            h2.set_size(0);
            h2.set_mode(0o777);
            h2.set_link_name("..").unwrap();
            h2.set_cksum();
            builder
                .append_data(&mut h2, "a/b/escape", &b""[..])
                .unwrap();
            builder.finish().unwrap();
        }
        assert_eq!(
            extract_tar_gz_safely(&chained, &dir.path().join("out_chained"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidManifest
        );

        let fw_sym = dir.path().join("hermes.tar.gz");
        {
            let file = File::create(&fw_sym).unwrap();
            let enc = GzEncoder::new(file, Compression::fast());
            let mut builder = tar::Builder::new(enc);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            h.set_link_name("1").unwrap();
            h.set_cksum();
            builder
                .append_data(&mut h, "hermesvm.framework/Versions/Current", &b""[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let ok_out = dir.path().join("out_ok");
        extract_tar_gz_safely(&fw_sym, &ok_out).unwrap();
        assert_eq!(
            fs::read_link(ok_out.join("hermesvm.framework/Versions/Current")).unwrap(),
            PathBuf::from("1")
        );
    }

    #[test]
    fn rejects_hardlinks_in_tar_archive() {
        let dir = TempDir::new().unwrap();
        let archive = dir.path().join("hardlink.tar.gz");
        {
            let file = File::create(&archive).unwrap();
            let enc = GzEncoder::new(file, Compression::fast());
            let mut builder = tar::Builder::new(enc);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(EntryType::Link);
            header.set_size(0);
            header.set_mode(0o644);
            header.set_link_name("/etc/passwd").unwrap();
            header.set_cksum();
            builder.append_data(&mut header, "evil", &b""[..]).unwrap();
            builder.finish().unwrap();
        }
        let out = dir.path().join("extracted");
        assert_eq!(
            extract_tar_gz_safely(&archive, &out).unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
        assert!(!out.exists());

        let missing = dir.path().join("hardlink_missing.tar.gz");
        {
            let file = File::create(&missing).unwrap();
            let enc = GzEncoder::new(file, Compression::fast());
            let mut builder = tar::Builder::new(enc);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(EntryType::Link);
            h.set_size(0);
            h.set_mode(0o644);
            h.set_link_name("../outside").unwrap();
            h.set_cksum();
            builder.append_data(&mut h, "evil", &b""[..]).unwrap();
            builder.finish().unwrap();
        }
        assert_eq!(
            extract_tar_gz_safely(&missing, &dir.path().join("out_missing"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn materializes_internal_archive_root_hardlink_to_regular_file() {
        let dir = TempDir::new().unwrap();
        let archive = dir.path().join("rn-core.tar.gz");
        {
            let file = File::create(&archive).unwrap();
            let enc = GzEncoder::new(file, Compression::fast());
            let mut builder = tar::Builder::new(enc);
            let body = b"module React {}\n";
            let mut h1 = tar::Header::new_gnu();
            h1.set_entry_type(EntryType::Regular);
            h1.set_size(body.len() as u64);
            h1.set_mode(0o644);
            h1.set_cksum();
            builder
                .append_data(
                    &mut h1,
                    "React.xcframework/Modules/module.modulemap",
                    &body[..],
                )
                .unwrap();

            let mut h2 = tar::Header::new_gnu();
            h2.set_entry_type(EntryType::Link);
            h2.set_size(0);
            h2.set_mode(0o644);
            h2.set_link_name("React.xcframework/Modules/module.modulemap")
                .unwrap();
            h2.set_cksum();
            builder
                .append_data(
                    &mut h2,
                    "React.xcframework/ios-arm64/React.framework/Modules/module.modulemap",
                    &b""[..],
                )
                .unwrap();
            builder.finish().unwrap();
        }
        let out = dir.path().join("extracted_ok");
        extract_tar_gz_safely(&archive, &out).unwrap();
        let copy = fs::read_to_string(
            out.join("React.xcframework/ios-arm64/React.framework/Modules/module.modulemap"),
        )
        .unwrap();
        assert_eq!(copy, "module React {}\n");
    }

    fn handle_mock_http_conn(
        mut stream: std::net::TcpStream,
        handler: &(impl Fn(String) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync),
    ) {
        use std::fmt::Write as _;
        use std::io::BufRead;
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut req_text = String::new();
        while let Ok(n) = reader.read_line(&mut req_text) {
            if n == 0 || req_text.ends_with("\r\n\r\n") {
                break;
            }
        }
        let (code, headers, body) = handler(req_text);
        let reason = match code {
            200 => "OK",
            206 => "Partial Content",
            404 => "Not Found",
            416 => "Range Not Satisfiable",
            _ => "Error",
        };
        let mut resp = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in headers {
            let _ = write!(resp, "{k}: {v}\r\n").ok();
        }
        resp.push_str("\r\n");
        let _ = (
            stream.write_all(resp.as_bytes()).ok(),
            stream.write_all(&body).ok(),
        );
    }

    fn spawn_mock_http_server(
        handler: impl Fn(String) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync + 'static,
        max_requests: usize,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                handle_mock_http_conn(stream, &handler);
            }
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    #[test]
    fn downloads_verifies_sha256_recovers_416_and_supports_offline_cache() {
        let dir = TempDir::new().unwrap();
        let src_tar = dir.path().join("src.tar.gz");
        build_tar_gz(&src_tar, &[("React.xcframework/Info.plist", b"<plist/>")]);
        let tar_bytes = fs::read(&src_tar).unwrap();
        let tar_sha256 = hash_file_streaming(&src_tar).unwrap();

        let cache1 = dir.path().join("cache1");
        let fws1 = dir.path().join("fws1");
        fs::create_dir_all(&cache1).unwrap();
        let stale_part = cache1.join("react-native-core-0.88.1-debug.tar.gz.part");
        fs::write(&stale_part, vec![b'X'; tar_bytes.len() + 64]).unwrap();

        let bytes_ok = tar_bytes;
        let sha_ok = tar_sha256.clone();
        let (base_ok, srv_ok) = spawn_mock_http_server(
            move |req| {
                let first = req.lines().next().unwrap_or("");
                if first.contains(".sha256") {
                    return (200, vec![], sha_ok.as_bytes().to_vec());
                }
                if req.to_ascii_lowercase().contains("range:") {
                    return (416, vec![], Vec::new());
                }
                (200, vec![], bytes_ok.clone())
            },
            3,
        );
        let specs =
            maven_artifact_urls_with_base(&base_ok, "0.88.1", "1.0.0", BuildConfiguration::Debug);
        let (extracted, got_sha) = ensure_artifact_extracted_with_policy(
            &specs.react_core,
            &cache1,
            &fws1,
            BuildConfiguration::Debug,
            &ArtifactFetchPolicy::default(),
        )
        .unwrap();
        srv_ok.join().unwrap();
        assert_eq!(got_sha, tar_sha256);
        assert!(extracted.join("Info.plist").is_file());
        assert!(!stale_part.exists());

        let (cached_path, _) = ensure_artifact_extracted_with_policy(
            &specs.react_core,
            &cache1,
            &fws1,
            BuildConfiguration::Debug,
            &ArtifactFetchPolicy {
                maven_base_url: None,
                offline: true,
            },
        )
        .unwrap();
        assert_eq!(cached_path, extracted);
    }

    #[test]
    fn rejects_corrupt_digest_and_offline_miss() {
        let dir = TempDir::new().unwrap();
        let src_tar = dir.path().join("src.tar.gz");
        build_tar_gz(&src_tar, &[("React.xcframework/Info.plist", b"<plist/>")]);
        let tar_bytes = fs::read(&src_tar).unwrap();

        let abc_path = dir.path().join("abc.txt");
        fs::write(&abc_path, b"abc").unwrap();
        assert_eq!(
            sha1_file_streaming(&abc_path).unwrap(),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );

        let (base_bad, srv_bad) = spawn_mock_http_server(
            move |req| {
                if req.lines().next().unwrap_or("").contains(".sha256") {
                    return (200, vec![], vec![b'0'; 64]);
                }
                (200, vec![], tar_bytes.clone())
            },
            2,
        );
        let cache2 = dir.path().join("cache2");
        let spec_bad =
            maven_artifact_urls_with_base(&base_bad, "0.88.1", "1.0.0", BuildConfiguration::Debug);
        let err_bad = ensure_artifact_extracted(
            &spec_bad.react_core,
            &cache2,
            &dir.path().join("fws2"),
            BuildConfiguration::Debug,
        )
        .unwrap_err();
        srv_bad.join().unwrap();
        assert_eq!(err_bad.code(), ErrorCode::InvalidManifest);
        assert!(
            !cache2
                .join("react-native-core-0.88.1-debug.tar.gz.part")
                .exists()
        );

        let err_offline = ensure_artifact_extracted_with_policy(
            &spec_bad.react_core,
            &dir.path().join("empty_cache"),
            &dir.path().join("fws_off"),
            BuildConfiguration::Debug,
            &ArtifactFetchPolicy {
                maven_base_url: None,
                offline: true,
            },
        )
        .unwrap_err();
        assert_eq!(err_offline.code(), ErrorCode::IoError);
    }

    #[test]
    fn rejects_mismatched_206_content_range_and_fails_fast_on_404() {
        let dir = TempDir::new().unwrap();
        let src_tar = dir.path().join("src.tar.gz");
        build_tar_gz(&src_tar, &[("React.xcframework/Info.plist", b"<plist/>")]);
        let tar_bytes = fs::read(&src_tar).unwrap();
        let tar_sha256 = hash_file_streaming(&src_tar).unwrap();

        let sha_r = tar_sha256.clone();
        let (base_r, srv_r) = spawn_mock_http_server(
            move |req| {
                if req.lines().next().unwrap_or("").contains(".sha256") {
                    return (200, vec![], sha_r.as_bytes().to_vec());
                }
                (
                    206,
                    vec![(
                        "Content-Range".to_owned(),
                        format!("bytes 0-{}/{}", tar_bytes.len() - 1, tar_bytes.len()),
                    )],
                    tar_bytes.clone(),
                )
            },
            2,
        );
        let cache3 = dir.path().join("cache3");
        fs::create_dir_all(&cache3).unwrap();
        fs::write(
            cache3.join("react-native-core-0.88.1-debug.tar.gz.part"),
            b"123",
        )
        .unwrap();
        let spec_r =
            maven_artifact_urls_with_base(&base_r, "0.88.1", "1.0.0", BuildConfiguration::Debug);
        let err_r = ensure_artifact_extracted(
            &spec_r.react_core,
            &cache3,
            &dir.path().join("fws3"),
            BuildConfiguration::Debug,
        )
        .unwrap_err();
        srv_r.join().unwrap();
        assert_eq!(err_r.code(), ErrorCode::InvalidManifest);

        let (base_404, srv_404) = spawn_mock_http_server(
            move |req| {
                if req.lines().next().unwrap_or("").contains(".sha256") {
                    return (200, vec![], tar_sha256.as_bytes().to_vec());
                }
                (404, vec![], Vec::new())
            },
            2,
        );
        let spec_404 =
            maven_artifact_urls_with_base(&base_404, "0.88.1", "1.0.0", BuildConfiguration::Debug);
        let err_404 = ensure_artifact_extracted(
            &spec_404.react_core,
            &dir.path().join("cache404"),
            &dir.path().join("fws404"),
            BuildConfiguration::Debug,
        )
        .unwrap_err();
        srv_404.join().unwrap();
        assert_eq!(err_404.code(), ErrorCode::IoError);
    }

    struct CachedArchive {
        _dir: TempDir,
        spec: MavenArtifactSpec,
        cache: PathBuf,
        frameworks: PathBuf,
        archive: PathBuf,
        extract_root: PathBuf,
    }

    impl CachedArchive {
        /// Caches `archive_bytes` with a sidecar recording `digest`, without extracting anything.
        fn new(archive_bytes: &[u8], digest: &str) -> Self {
            let dir = TempDir::new().unwrap();
            let cache = dir.path().join("cache");
            let frameworks = dir.path().join("frameworks");
            fs::create_dir_all(&cache).unwrap();
            let archive = cache.join("react-native-core-0.88.1-debug.tar.gz");
            fs::write(&archive, archive_bytes).unwrap();
            write_digest(&append_suffix(&archive, ".sha256"), digest).unwrap();
            let extract_root = frameworks.join(format!(
                "react-native-core-0.88.1-debug-{}",
                digest.get(..16).unwrap()
            ));
            Self {
                _dir: dir,
                spec: maven_artifact_urls("0.88.1", "1.0.0", BuildConfiguration::Debug).react_core,
                cache,
                frameworks,
                archive,
                extract_root,
            }
        }

        fn info_plist(&self) -> PathBuf {
            self.extract_root.join("React.xcframework/Info.plist")
        }

        fn write_extracted_folder(&self) {
            fs::create_dir_all(self.info_plist().parent().unwrap()).unwrap();
            fs::write(self.info_plist(), b"<extracted/>").unwrap();
        }

        /// Rewrites the archive until the clock shows a change time after the extraction.
        fn replace_archive(&self, bytes: &[u8]) {
            for _ in 0..1000 {
                fs::write(&self.archive, bytes).unwrap();
                if !unchanged_since_extraction(&self.archive, &self.info_plist()).unwrap() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("change time never advanced");
        }

        fn ensure(&self) -> Result<(PathBuf, String), XdevError> {
            ensure_artifact_extracted_with_progress(
                &self.spec,
                &self.cache,
                &self.frameworks,
                BuildConfiguration::Debug,
                &ArtifactFetchPolicy {
                    maven_base_url: None,
                    offline: true,
                },
                false,
            )
        }
    }

    fn tar_gz_bytes_and_digest(plist: &[u8]) -> (Vec<u8>, String) {
        let dir = TempDir::new().unwrap();
        let tar = dir.path().join("src.tar.gz");
        build_tar_gz(&tar, &[("React.xcframework/Info.plist", plist)]);
        (fs::read(&tar).unwrap(), hash_file_streaming(&tar).unwrap())
    }

    #[test]
    fn reuses_extracted_folder_without_reading_the_archive() {
        // The bytes do not match the digest, so any attempt to hash them would fail.
        let digest = "ab".repeat(32);
        let cached = CachedArchive::new(b"never read", &digest);
        cached.write_extracted_folder();

        let (bundle, got) = cached.ensure().unwrap();
        assert_eq!(got, digest);
        assert_eq!(bundle, cached.extract_root.join("React.xcframework"));
        assert_eq!(
            fs::read(cached.info_plist()).unwrap(),
            b"<extracted/>",
            "the extracted folder must be left alone"
        );
    }

    #[test]
    fn hashes_archive_before_extracting_a_missing_or_incomplete_folder() {
        let bad = CachedArchive::new(b"truncated", &"ab".repeat(32));
        assert_eq!(bad.ensure().unwrap_err().code(), ErrorCode::InvalidManifest);
        assert!(!bad.extract_root.exists());

        // An interrupted extraction leaves only its staging folder; older ones may lack the plist.
        fs::create_dir_all(bad.frameworks.join("leftover.staging.1.0")).unwrap();
        fs::create_dir_all(bad.extract_root.join("React.xcframework")).unwrap();
        assert_eq!(bad.ensure().unwrap_err().code(), ErrorCode::InvalidManifest);
        assert!(!bad.info_plist().exists());

        let (bytes, digest) = tar_gz_bytes_and_digest(b"<plist/>");
        let good = CachedArchive::new(&bytes, &digest);
        fs::create_dir_all(good.extract_root.join("React.xcframework")).unwrap();
        good.ensure().unwrap();
        assert_eq!(fs::read(good.info_plist()).unwrap(), b"<plist/>");
    }

    #[test]
    fn hashes_archive_replaced_after_extraction() {
        let (bytes, digest) = tar_gz_bytes_and_digest(b"<old/>");
        let cached = CachedArchive::new(&bytes, &digest);
        cached.ensure().unwrap();

        cached.replace_archive(b"truncated");
        assert_eq!(
            cached.ensure().unwrap_err().code(),
            ErrorCode::InvalidManifest
        );

        // Same version, different content, matching sidecar: the new content is what gets used.
        let (new_bytes, new_digest) = tar_gz_bytes_and_digest(b"<new/>");
        cached.replace_archive(&new_bytes);
        write_digest(&append_suffix(&cached.archive, ".sha256"), &new_digest).unwrap();
        let (bundle, got) = cached.ensure().unwrap();
        assert_eq!(got, new_digest);
        assert_eq!(fs::read(bundle.join("Info.plist")).unwrap(), b"<new/>");
    }

    #[test]
    fn missing_edited_or_malformed_sidecar_never_reuses_the_folder() {
        let digest = "ab".repeat(32);
        for edited in [
            String::new(),
            "ab".repeat(8),
            "zz".repeat(32),
            "cd".repeat(32),
        ] {
            let cached = CachedArchive::new(b"never read", &digest);
            cached.write_extracted_folder();
            write_digest(&append_suffix(&cached.archive, ".sha256"), &edited).unwrap();
            assert_eq!(
                cached.ensure().unwrap_err().code(),
                ErrorCode::InvalidManifest,
                "sidecar {edited:?}"
            );
        }
        let cached = CachedArchive::new(b"never read", &digest);
        cached.write_extracted_folder();
        fs::remove_file(append_suffix(&cached.archive, ".sha256")).unwrap();
        assert_eq!(
            cached.ensure().unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn symlinked_extracted_folder_is_still_rejected() {
        use std::os::unix::fs::symlink;
        let (bytes, digest) = tar_gz_bytes_and_digest(b"<plist/>");
        let cached = CachedArchive::new(&bytes, &digest);
        cached.write_extracted_folder();
        let elsewhere = cached.frameworks.join("elsewhere");
        fs::rename(&cached.extract_root, &elsewhere).unwrap();
        symlink(&elsewhere, &cached.extract_root).unwrap();
        assert_eq!(
            cached.ensure().unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn concurrent_calls_extract_once_and_agree() {
        let (bytes, digest) = tar_gz_bytes_and_digest(b"<plist/>");
        let cached = CachedArchive::new(&bytes, &digest);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4).map(|_| scope.spawn(|| cached.ensure())).collect();
            for worker in workers {
                assert_eq!(worker.join().unwrap().unwrap().1, digest);
            }
        });
        assert_eq!(fs::read_dir(&cached.frameworks).unwrap().count(), 1);
    }

    #[test]
    fn enforces_sidecars_validates_tokens_and_separates_mirror_caches() {
        let dir = TempDir::new().unwrap();
        let src_tar = dir.path().join("src.tar.gz");
        build_tar_gz(&src_tar, &[("React.xcframework/Info.plist", b"<plist/>")]);
        let cache = dir.path().join("cache");
        let fws = dir.path().join("fws");
        fs::create_dir_all(&cache).unwrap();

        let mut bad_spec =
            maven_artifact_urls("0.88.1", "1.0.0", BuildConfiguration::Debug).react_core;
        bad_spec.version = "../evil".to_owned();
        assert_eq!(
            ensure_artifact_extracted(&bad_spec, &cache, &fws, BuildConfiguration::Debug)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );

        let good = maven_artifact_urls("0.88.1", "1.0.0", BuildConfiguration::Debug).react_core;
        fs::copy(
            &src_tar,
            cache.join("react-native-core-0.88.1-debug.tar.gz"),
        )
        .unwrap();
        let err_no_sidecar = ensure_artifact_extracted_with_policy(
            &good,
            &cache,
            &fws,
            BuildConfiguration::Debug,
            &ArtifactFetchPolicy {
                maven_base_url: None,
                offline: true,
            },
        )
        .unwrap_err();
        assert_eq!(err_no_sidecar.code(), ErrorCode::InvalidManifest);

        let policy_a = ArtifactFetchPolicy {
            maven_base_url: Some("https://mirror-a.example/maven2".to_owned()),
            offline: false,
        };
        let policy_b = ArtifactFetchPolicy {
            maven_base_url: Some("https://mirror-b.example/maven2".to_owned()),
            offline: false,
        };
        assert_ne!(
            cache_archive_stem(&good, "debug", &policy_a),
            cache_archive_stem(&good, "debug", &policy_b)
        );
        assert!(parse_content_range("bytes 0-9/10").is_some());
        assert!(parse_content_range("bytes 5-4/10").is_none());
        assert!(parse_content_range("bytes 0-9/*").is_none());
    }

    #[test]
    fn download_and_extraction_emit_formatted_progress_lines() {
        let dir = TempDir::new().unwrap();
        let src_tar = dir.path().join("src.tar.gz");
        build_tar_gz(&src_tar, &[("React.xcframework/Info.plist", b"<plist/>")]);
        let tar_bytes = fs::read(&src_tar).unwrap();
        let tar_sha256 = hash_file_streaming(&src_tar).unwrap();

        let (base, srv) = spawn_mock_http_server(
            move |req| {
                if req.lines().next().unwrap_or("").contains(".sha256") {
                    return (200, vec![], tar_sha256.as_bytes().to_vec());
                }
                (200, vec![], tar_bytes.clone())
            },
            2,
        );
        let specs =
            maven_artifact_urls_with_base(&base, "0.88.1", "1.0.0", BuildConfiguration::Debug);
        let archive_dest = dir
            .path()
            .join("cache/react-native-core-0.88.1-debug.tar.gz");
        fs::create_dir_all(archive_dest.parent().unwrap()).unwrap();
        let mut dl_buf = Vec::new();
        {
            let mut sink: Option<&mut dyn Write> = Some(&mut dl_buf);
            download_and_verify(
                &specs.react_core.url,
                &archive_dest,
                "react-native-core",
                &mut sink,
            )
            .unwrap();
        }
        srv.join().unwrap();
        let dl_log = String::from_utf8(dl_buf).unwrap();
        assert!(
            dl_log.contains("[react-native-core] downloading "),
            "{dl_log}"
        );
        assert!(dl_log.contains("100%, "), "{dl_log}");
        assert!(dl_log.contains("MiB/s)"), "{dl_log}");
        assert!(
            dl_log.contains("[react-native-core] verifying SHA-256"),
            "{dl_log}"
        );

        let extract_dest = dir.path().join("out");
        let mut ext_buf = Vec::new();
        {
            let mut sink: Option<&mut dyn Write> = Some(&mut ext_buf);
            extract_tar_gz_into_root(&archive_dest, &extract_dest, "react-native-core", &mut sink)
                .unwrap();
        }
        let ext_log = String::from_utf8(ext_buf).unwrap();
        assert!(
            ext_log.contains("[react-native-core] extracting "),
            "{ext_log}"
        );
        assert!(
            ext_log.contains("[react-native-core] extracted ") && ext_log.contains("1 entries"),
            "{ext_log}"
        );
        assert_eq!(format_mib_tenths(0), "0.0 MiB");
        assert_eq!(format_mib_tenths(1024), "0.1 MiB");
        assert_eq!(format_mib_tenths(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(
            format_speed_mib_per_sec(10 * 1024 * 1024, Duration::from_secs(2)),
            "5.0 MiB/s"
        );
    }

    #[test]
    fn single_pass_download_sha1_verifies_writes_sha256_sidecar_and_rejects_mismatch() {
        let dir = TempDir::new().unwrap();
        let src_tar = dir.path().join("src.tar.gz");
        build_tar_gz(&src_tar, &[("Demo.xcframework/Info.plist", b"<plist/>")]);
        let archive = fs::read(&src_tar).unwrap();
        let sha1_hex = sha1_file_streaming(&src_tar).unwrap();
        let want_sha256 = hash_file_streaming(&src_tar).unwrap();

        let (base, srv) = spawn_mock_http_server(
            move |req| {
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains(".sha256") {
                    return (404, vec![], Vec::new());
                }
                if first_line.contains(".sha1") {
                    return (200, vec![], sha1_hex.as_bytes().to_vec());
                }
                (200, vec![], archive.clone())
            },
            3,
        );
        let url = format!("{base}/hermes-ios.tar.gz");
        let dest = dir.path().join("cache/hermes-ios.tar.gz");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let mut sink = None;
        let got_sha256 = download_and_verify(&url, &dest, "hermes", &mut sink).unwrap();
        srv.join().unwrap();
        assert_eq!(got_sha256, want_sha256);
        assert_eq!(
            fs::read_to_string(append_suffix(&dest, ".sha256"))
                .unwrap()
                .trim(),
            want_sha256
        );
        assert!(dest.is_file());

        // Mismatched SHA-1 cleans up .part cleanly without creating final archive.
        let (bad_base, bad_srv) = spawn_mock_http_server(
            move |req| {
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains(".sha256") {
                    return (404, vec![], Vec::new());
                }
                if first_line.contains(".sha1") {
                    return (
                        200,
                        vec![],
                        b"0000000000000000000000000000000000000000".to_vec(),
                    );
                }
                (200, vec![], b"corrupt-payload".to_vec())
            },
            3,
        );
        let bad_dest = dir.path().join("cache/bad.tar.gz");
        let mut bad_sink = None;
        let err = download_and_verify(
            &format!("{bad_base}/bad.tar.gz"),
            &bad_dest,
            "bad",
            &mut bad_sink,
        )
        .unwrap_err();
        bad_srv.join().unwrap();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);
        assert!(!bad_dest.exists());
        assert!(!append_suffix(&bad_dest, ".part").exists());
    }

    /// Short waits, long enough that a busy machine still answers a healthy request in time.
    const TEST_TIMINGS: HttpTimings = HttpTimings {
        connect: Duration::from_secs(5),
        response: Duration::from_millis(400),
        body_idle: Duration::from_millis(400),
        retry_delay: Duration::from_millis(1),
        digest_window: Duration::from_mins(1),
    };

    /// What a faulty server does with one request.
    enum Reply {
        /// Declare `declared` body bytes, send `body`, then close the connection.
        Send {
            head: String,
            declared: usize,
            body: Vec<u8>,
        },
        /// The same, but keep the connection open and silent until the client gives up.
        Stall {
            head: String,
            declared: usize,
            body: Vec<u8>,
        },
        /// Never answer.
        Silent,
        /// Send the body in pieces with a pause before each one.
        Paced(Vec<u8>, usize, Duration),
    }

    fn send(body: &[u8]) -> Reply {
        Reply::Send {
            head: "200 OK".to_owned(),
            declared: body.len(),
            body: body.to_vec(),
        }
    }

    fn status(line: &str) -> Reply {
        Reply::Send {
            head: line.to_owned(),
            declared: 0,
            body: Vec::new(),
        }
    }

    fn range_start(request: &str) -> Option<usize> {
        let lower = request.to_ascii_lowercase();
        let (_, rest) = lower.split_once("range: bytes=")?;
        rest.split_once('-')?.0.parse().ok()
    }

    /// Answers with `bytes_sent_max` bytes from the requested offset, as a resumable server would.
    fn partial(archive: &[u8], request: &str, bytes_sent_max: usize) -> (String, usize, Vec<u8>) {
        let start = range_start(request).unwrap_or(0);
        let rest = archive.get(start..).unwrap();
        let head = if start == 0 {
            "200 OK".to_owned()
        } else {
            format!(
                "206 Partial Content\r\nContent-Range: bytes {start}-{}/{}",
                archive.len() - 1,
                archive.len()
            )
        };
        let body = rest.get(..bytes_sent_max.min(rest.len())).unwrap();
        (head, rest.len(), body.to_vec())
    }

    fn drop_after(archive: &[u8], request: &str, bytes_sent_max: usize) -> Reply {
        let (head, declared, body) = partial(archive, request, bytes_sent_max);
        Reply::Send {
            head,
            declared,
            body,
        }
    }

    fn stall_after(archive: &[u8], request: &str, bytes_sent_max: usize) -> Reply {
        let (head, declared, body) = partial(archive, request, bytes_sent_max);
        Reply::Stall {
            head,
            declared,
            body,
        }
    }

    fn serve_faulty_conn(mut stream: std::net::TcpStream, reply: Reply) {
        let head = |line: &str, len: usize| {
            format!("HTTP/1.1 {line}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
        };
        let hold = match reply {
            Reply::Silent => true,
            Reply::Send {
                head: line,
                declared,
                body,
            } => {
                drop(stream.write_all(head(&line, declared).as_bytes()));
                drop(stream.write_all(&body));
                false
            }
            Reply::Stall {
                head: line,
                declared,
                body,
            } => {
                drop(stream.write_all(head(&line, declared).as_bytes()));
                drop(stream.write_all(&body));
                true
            }
            Reply::Paced(body, chunk_bytes, pause) => {
                drop(stream.write_all(head("200 OK", body.len()).as_bytes()));
                for chunk in body.chunks(chunk_bytes) {
                    std::thread::sleep(pause);
                    drop(stream.write_all(chunk));
                }
                false
            }
        };
        if hold {
            // Returns once the client closes its side.
            drop(stream.read(&mut [0u8; 1]));
        }
    }

    /// Serves `handler(request, earlier requests for the same kind of file)` and logs requests.
    fn spawn_faulty_server(
        handler: impl Fn(&str, usize) -> Reply + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.tar.gz", listener.local_addr().unwrap());
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let requests = std::sync::Arc::clone(&log);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut raw = Vec::new();
                while !raw.ends_with(b"\r\n\r\n") {
                    let mut byte = [0u8; 1];
                    stream.read_exact(&mut byte).unwrap();
                    raw.extend_from_slice(&byte);
                }
                let request = String::from_utf8(raw).unwrap();
                let earlier = {
                    let mut seen = requests.lock().unwrap();
                    let path = request_path(&request);
                    let earlier = seen.iter().filter(|r| request_path(r) == path).count();
                    seen.push(request.clone());
                    earlier
                };
                let reply = handler(&request, earlier);
                std::thread::spawn(move || serve_faulty_conn(stream, reply));
            }
        });
        (url, log)
    }

    fn request_path(request: &str) -> String {
        request.split_whitespace().nth(1).unwrap().to_owned()
    }

    fn count_path(log: &std::sync::Mutex<Vec<String>>, path: &str) -> usize {
        let seen = log.lock().unwrap();
        seen.iter().filter(|r| request_path(r) == path).count()
    }

    fn archive_range_starts(log: &std::sync::Mutex<Vec<String>>) -> Vec<Option<usize>> {
        let seen = log.lock().unwrap();
        seen.iter()
            .filter(|r| request_path(r) == "/a.tar.gz")
            .map(|r| range_start(r))
            .collect()
    }

    fn test_archive(len: usize) -> (Vec<u8>, String) {
        let bytes: Vec<u8> = (0..=250u8).cycle().take(len).collect();
        let sha256 = hex_lower(&Sha256::digest(&bytes));
        (bytes, sha256)
    }

    /// Downloads a test archive while `faults` answers every archive request.
    fn download_through(
        archive_bytes: usize,
        faults: impl Fn(&[u8], &str, usize) -> Reply + Send + 'static,
    ) -> (Result<(), XdevError>, Vec<Option<usize>>) {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("a.tar.gz");
        let (archive, sha256) = test_archive(archive_bytes);
        let served = archive.clone();
        let (url, log) = spawn_faulty_server(move |request, earlier| {
            if request_path(request) == "/a.tar.gz.sha256" {
                return send(sha256.as_bytes());
            }
            faults(&served, request, earlier)
        });
        let http = ArtifactHttp::new(TEST_TIMINGS);
        let result = download_and_verify_with(&http, &url, &dest, "demo", &mut None);
        if result.is_ok() {
            assert_eq!(fs::read(&dest).unwrap(), archive);
        }
        (result.map(drop), archive_range_starts(&log))
    }

    #[test]
    fn slow_steady_body_outlives_the_response_and_idle_limits() {
        // Five pauses of 150 ms add up to almost twice either limit. This pins two ureq details:
        // the body limit restarts on every read, and the response limit ends with the headers.
        let (result, starts) = download_through(500, |archive, _, _| {
            Reply::Paced(archive.to_vec(), 100, Duration::from_millis(150))
        });
        result.unwrap();
        assert_eq!(starts, [None], "a steady body must not be interrupted");
    }

    #[test]
    fn stalled_body_resumes_from_the_received_bytes() {
        let (result, starts) = download_through(1000, |archive, request, earlier| {
            if earlier == 0 {
                stall_after(archive, request, 600)
            } else {
                drop_after(archive, request, usize::MAX)
            }
        });
        result.unwrap();
        assert_eq!(starts, [None, Some(600)]);
    }

    #[test]
    fn missing_response_headers_are_retried() {
        let (result, starts) = download_through(1000, |archive, _, earlier| {
            if earlier == 0 {
                Reply::Silent
            } else {
                send(archive)
            }
        });
        result.unwrap();
        assert_eq!(starts, [None, None]);
    }

    #[test]
    fn drops_do_not_use_up_attempts_while_the_download_advances() {
        let (result, starts) = download_through(2000, |archive, request, _| {
            drop_after(archive, request, 100)
        });
        result.unwrap();
        let want: Vec<Option<usize>> = (0..20).map(|i| (i > 0).then_some(i * 100)).collect();
        assert_eq!(starts, want);
    }

    #[test]
    fn attempts_without_new_bytes_are_bounded() {
        let failures_max = usize::try_from(DOWNLOAD_FAILURES_MAX).unwrap();
        let (result, starts) = download_through(1000, |archive, request, _| {
            let sent = if range_start(request).is_none() {
                300
            } else {
                0
            };
            drop_after(archive, request, sent)
        });
        assert_eq!(result.unwrap_err().code(), ErrorCode::IoError);
        assert_eq!(starts.len(), failures_max);

        // A server that ignores Range sends the same first bytes again. That is not progress.
        let (result, starts) = download_through(1000, |archive, _, _| drop_after(archive, "", 300));
        assert_eq!(result.unwrap_err().code(), ErrorCode::IoError);
        assert_eq!(starts.len(), failures_max);
    }

    #[test]
    fn total_attempts_are_bounded_when_a_server_trickles_bytes() {
        let (result, starts) =
            download_through(1000, |archive, request, _| drop_after(archive, request, 1));
        assert_eq!(result.unwrap_err().code(), ErrorCode::IoError);
        assert_eq!(
            starts.len(),
            usize::try_from(DOWNLOAD_ATTEMPTS_MAX).unwrap()
        );
    }

    #[test]
    fn checksum_requests_retry_transient_failures_but_not_404() {
        let http = ArtifactHttp::new(TEST_TIMINGS);
        let (_, sha256) = test_archive(10);
        let want = ExpectedDigest::Sha256(sha256.clone());
        let (url, log) = spawn_faulty_server(move |_, earlier| match earlier {
            0 => status("503 Service Unavailable"),
            1 => Reply::Silent,
            2 => Reply::Stall {
                head: "200 OK".to_owned(),
                declared: 64,
                body: b"abc".to_vec(),
            },
            _ => send(sha256.as_bytes()),
        });
        assert_eq!(fetch_expected_digest(&http, &url).unwrap(), want);
        assert_eq!(count_path(&log, "/a.tar.gz.sha256"), 4);
        assert_eq!(count_path(&log, "/a.tar.gz.sha1"), 0);

        let sha1 = "a".repeat(40);
        let want = ExpectedDigest::Sha1(sha1.clone());
        let (url, log) = spawn_faulty_server(move |request, _| {
            if request_path(request) == "/a.tar.gz.sha1" {
                send(sha1.as_bytes())
            } else {
                status("404 Not Found")
            }
        });
        assert_eq!(fetch_expected_digest(&http, &url).unwrap(), want);
        assert_eq!(count_path(&log, "/a.tar.gz.sha256"), 1);
    }

    #[test]
    fn checksum_retries_are_bounded_by_count_and_by_time() {
        let requests_until_error = |timings: HttpTimings, line: &'static str| {
            let (url, log) = spawn_faulty_server(move |_, _| status(line));
            let http = ArtifactHttp::new(timings);
            assert!(fetch_expected_digest(&http, &url).is_err());
            count_path(&log, "/a.tar.gz.sha256")
        };
        let unavailable = "503 Service Unavailable";
        assert_eq!(
            requests_until_error(TEST_TIMINGS, unavailable),
            usize::try_from(DIGEST_ATTEMPTS_MAX).unwrap()
        );
        assert_eq!(requests_until_error(TEST_TIMINGS, "403 Forbidden"), 1);
        let no_window = HttpTimings {
            digest_window: Duration::ZERO,
            ..TEST_TIMINGS
        };
        assert_eq!(requests_until_error(no_window, unavailable), 1);
    }
}
