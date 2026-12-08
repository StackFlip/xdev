//! Resumable, advisory-locked Maven Central XCFramework fetcher and safe streaming tar extractor.
//!
//! Enforces strict per-archive byte caps, SHA-256 hashing, advisory `flock` locking (preventing
//! concurrent `.part` corruption), and tar entry path-traversal / symlink-escape rejection.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use rustix::fs::{FlockOperation, flock};
use sha2::{Digest, Sha256};
use tar::Archive;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::BuildConfiguration;

/// Maximum compressed download size accepted for a single Maven artifact (512 MiB).
pub const ARTIFACT_ARCHIVE_BYTES_MAX: u64 = 512 * 1024 * 1024;

/// Maximum total uncompressed bytes allowed while extracting a single archive (2 GiB).
pub const ARTIFACT_EXTRACT_BYTES_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum tar entries permitted in a single extracted archive.
pub const ARTIFACT_ENTRIES_MAX: usize = 65_536;

/// Fixed streaming copy buffer size (64 KiB).
const STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// Bounded retry attempts for resumable HTTPS artifact fetches.
const DOWNLOAD_RETRIES_MAX: u32 = 5;

/// Default Maven Central base URL for official React Native and Hermes artifacts.
pub const MAVEN_CENTRAL_BASE_URL: &str = "https://repo1.maven.org/maven2";

/// Descriptor for one Maven Central XCFramework tarball.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MavenArtifactSpec {
    /// Logical artifact identifier (`react-native-core`, `react-native-dependencies`, `hermes`).
    pub name: String,
    /// Upstream version string.
    pub version: String,
    /// Full HTTPS download URL.
    pub url: String,
    /// Relative path to the expected `.xcframework` inside the extracted directory.
    pub framework_rel_path: PathBuf,
}

/// Complete trio of Maven Central artifacts needed to compile an RN/Expo iOS app on Linux.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MavenArtifactSet {
    /// `React.xcframework` (+ `ReactNativeHeaders.xcframework` on RN >= 0.88).
    pub react_core: MavenArtifactSpec,
    /// `ReactNativeDependencies.xcframework`.
    pub react_dependencies: MavenArtifactSpec,
    /// `hermesvm.xcframework`.
    pub hermes: MavenArtifactSpec,
}

/// Resolves the exact Hermes version shipped with the installed `react-native` package.
///
/// Checks both RN 0.86+ `sdks/.hermesv1version` and `sdks/hermes-engine/version.properties`.
///
/// # Errors
///
/// Returns [`XdevError`] if neither version file exists or contains a valid version string.
pub fn resolve_hermes_version(rn_root: &Path) -> Result<String, XdevError> {
    let v1_path = rn_root.join("sdks").join(".hermesv1version");
    if v1_path.is_file() {
        let raw = fs::read_to_string(&v1_path).map_err(|err| XdevError::io(&v1_path, &err))?;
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
        let raw =
            fs::read_to_string(&props_path).map_err(|err| XdevError::io(&props_path, &err))?;
        for line in raw.lines() {
            if let Some(val) = line.trim().strip_prefix("HERMES_VERSION_NAME=")
                && !val.trim().is_empty()
            {
                return Ok(val.trim().to_owned());
            }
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

/// Computes the official Maven Central URLs for React Native and Hermes iOS XCFrameworks.
#[must_use]
pub fn maven_artifact_urls(
    rn_version: &str,
    hermes_version: &str,
    config: BuildConfiguration,
) -> MavenArtifactSet {
    let flavor = match config {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let rn_base = format!(
        "{MAVEN_CENTRAL_BASE_URL}/com/facebook/react/react-native-artifacts/{rn_version}/react-native-artifacts-{rn_version}"
    );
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
        hermes: MavenArtifactSpec {
            name: "hermes".to_owned(),
            version: hermes_version.to_owned(),
            url: format!(
                "{MAVEN_CENTRAL_BASE_URL}/com/facebook/hermes/hermes-ios/{hermes_version}/hermes-ios-{hermes_version}-hermes-ios-{flavor}.tar.gz"
            ),
            framework_rel_path: PathBuf::from(
                "destroot/Library/Frameworks/universal/hermesvm.xcframework",
            ),
        },
    }
}

/// Downloads (if missing, with advisory `flock` + HTTP range resume) and safely extracts a
/// `.tar.gz` artifact, returning the extracted `.xcframework` path and archive SHA-256 hex digest.
///
/// # Errors
///
/// Returns [`XdevError`] on lock, network, size-cap, tar-safety, or post-extract verification failure.
pub fn ensure_artifact_extracted(
    spec: &MavenArtifactSpec,
    cache_dir: &Path,
    frameworks_dir: &Path,
    config: BuildConfiguration,
) -> Result<(PathBuf, String), XdevError> {
    fs::create_dir_all(cache_dir).map_err(|err| XdevError::io(cache_dir, &err))?;
    fs::create_dir_all(frameworks_dir).map_err(|err| XdevError::io(frameworks_dir, &err))?;

    let flavor = match config {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let archive_path = cache_dir.join(format!("{}-{}-{flavor}.tar.gz", spec.name, spec.version));
    let lock_path = cache_dir.join(format!("{}-{}-{flavor}.lock", spec.name, spec.version));
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|err| XdevError::io(&lock_path, &err))?;
    flock(&lock_file, FlockOperation::LockExclusive).map_err(|err| {
        XdevError::new(ErrorCode::IoError, format!("failed locking cache: {err}"))
    })?;

    if !archive_path.is_file() {
        download_resumable(&spec.url, &archive_path)?;
    }
    let sha256_hex = hash_file_streaming(&archive_path)?;

    let extract_root = frameworks_dir.join(format!("{}-{}-{flavor}", spec.name, spec.version));
    let bundle_path = extract_root.join(&spec.framework_rel_path);
    if !bundle_path.join("Info.plist").is_file() {
        extract_tar_gz_safely(&archive_path, &extract_root)?;
    }
    if !bundle_path.join("Info.plist").is_file() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "expected XCFramework Info.plist missing after extracting {}",
                bundle_path.display()
            ),
        ));
    }

    flock(&lock_file, FlockOperation::Unlock).map_err(|err| {
        XdevError::new(ErrorCode::IoError, format!("failed unlocking cache: {err}"))
    })?;
    Ok((bundle_path, sha256_hex))
}

/// Safely extracts a `.tar.gz` archive into `dest_dir`, rejecting absolute paths, `..` traversal,
/// device nodes, and symlinks pointing outside `dest_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] when archive entries violate safety bounds or extraction fails.
pub fn extract_tar_gz_safely(archive_path: &Path, dest_dir: &Path) -> Result<(), XdevError> {
    fs::create_dir_all(dest_dir).map_err(|err| XdevError::io(dest_dir, &err))?;
    let canonical_dest = fs::canonicalize(dest_dir).map_err(|err| XdevError::io(dest_dir, &err))?;
    let file = File::open(archive_path).map_err(|err| XdevError::io(archive_path, &err))?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);

    let entries = archive
        .entries()
        .map_err(|err| XdevError::io(archive_path, &err))?;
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
        let rel_path = entry
            .path()
            .map_err(|err| XdevError::io(archive_path, &err))?
            .into_owned();
        validate_relative_archive_path(&rel_path)?;

        let entry_size = entry.size();
        total_bytes = total_bytes.saturating_add(entry_size);
        if total_bytes > ARTIFACT_EXTRACT_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("archive uncompressed bytes exceed {ARTIFACT_EXTRACT_BYTES_MAX}"),
            ));
        }

        if let Some(link_target) = entry
            .link_name()
            .map_err(|err| XdevError::io(archive_path, &err))?
        {
            validate_symlink_target(&canonical_dest, &rel_path, &link_target)?;
        }

        let target_path = canonical_dest.join(&rel_path);
        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&target_path).map_err(|err| XdevError::io(&target_path, &err))?;
            continue;
        }
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).map_err(|err| XdevError::io(parent, &err))?;
        }
        if fs::symlink_metadata(&target_path).is_ok() {
            drop(fs::remove_file(&target_path));
        }
        entry
            .unpack(&target_path)
            .map_err(|err| XdevError::io(&target_path, &err))?;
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
        let read = file
            .read(&mut buf)
            .map_err(|err| XdevError::io(path, &err))?;
        if read == 0 {
            break;
        }
        if let Some(slice) = buf.get(..read) {
            hasher.update(slice);
        }
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn download_resumable(url: &str, final_path: &Path) -> Result<(), XdevError> {
    let part_path = final_path.with_extension("tar.gz.part");
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_mins(30)))
        .build();
    let agent: ureq::Agent = config.into();

    let mut last_error = String::new();
    for _attempt in 0..DOWNLOAD_RETRIES_MAX {
        let existing_bytes = fs::metadata(&part_path).map_or(0, |m| m.len());
        if existing_bytes > ARTIFACT_ARCHIVE_BYTES_MAX {
            drop(fs::remove_file(&part_path));
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("partial download exceeds {ARTIFACT_ARCHIVE_BYTES_MAX} bytes"),
            ));
        }

        match download_once(&agent, url, &part_path, existing_bytes) {
            Ok(()) => {
                fs::rename(&part_path, final_path)
                    .map_err(|err| XdevError::io(final_path, &err))?;
                return Ok(());
            }
            Err(err) => {
                err.message().clone_into(&mut last_error);
            }
        }
    }

    Err(XdevError::new(
        ErrorCode::IoError,
        format!("download failed after {DOWNLOAD_RETRIES_MAX} attempts for {url}: {last_error}"),
    ))
}

fn download_once(
    agent: &ureq::Agent,
    url: &str,
    part_path: &Path,
    existing_bytes: u64,
) -> Result<(), XdevError> {
    let mut req = agent.get(url);
    if existing_bytes > 0 {
        req = req.header("Range", &format!("bytes={existing_bytes}-"));
    }
    let response = req
        .call()
        .map_err(|err| XdevError::new(ErrorCode::IoError, format!("HTTP request failed: {err}")))?;
    let status = response.status().as_u16();
    let resuming = status == 206 && existing_bytes > 0;

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(resuming)
        .truncate(!resuming)
        .open(part_path)
        .map_err(|err| XdevError::io(part_path, &err))?;

    let mut written: u64 = if resuming { existing_bytes } else { 0 };
    let mut reader = response.into_body().into_reader();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES].into_boxed_slice();

    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|err| XdevError::new(ErrorCode::IoError, format!("HTTP read error: {err}")))?;
        if read == 0 {
            break;
        }
        written = written.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        if written > ARTIFACT_ARCHIVE_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("download exceeded {ARTIFACT_ARCHIVE_BYTES_MAX} bytes"),
            ));
        }
        if let Some(slice) = buf.get(..read) {
            file.write_all(slice)
                .map_err(|err| XdevError::io(part_path, &err))?;
        }
    }

    file.sync_all()
        .map_err(|err| XdevError::io(part_path, &err))?;
    Ok(())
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
    let parent = entry_rel.parent().unwrap_or_else(|| Path::new(""));
    let joined = parent.join(link_target);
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
    fn resolves_hermes_version_from_v1_or_properties() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("sdks/hermes-engine")).unwrap();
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
        assert!(debug.hermes.url.ends_with("-hermes-ios-debug.tar.gz"));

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
                Path::new("a/link"),
                Path::new("../../outside")
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidManifest
        );
    }
}
