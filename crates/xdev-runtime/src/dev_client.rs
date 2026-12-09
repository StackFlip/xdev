//! Prebuilt Dev Client `.ipa` fast-path inspector and USB installer (ADR-003).
//!
//! Validates `.ipa` ZIP central directories in pure Rust (zero `unsafe`, zero extra ZIP crate),
//! extracts `Payload/<App>.app/Info.plist` with bounded reads, verifies path-traversal safety,
//! and installs the Dev Client via `xtool install` before starting Metro.

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use flate2::read::DeflateDecoder;
use plist::Value;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::DeviceSelector;

const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_CD_SIG: u32 = 0x0201_4b50;
const ZIP_LOCAL_SIG: u32 = 0x0403_4b50;

/// Maximum `.ipa` archive file size accepted (2 GiB).
pub const IPA_BYTES_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum `Info.plist` entry size read from inside an `.ipa` (4 MiB).
const IPA_PLIST_BYTES_MAX: usize = 4 * 1024 * 1024;

/// Maximum central directory size read from an `.ipa` (32 MiB).
const ZIP_CD_BYTES_MAX: usize = 32 * 1024 * 1024;

/// Maximum tail bytes searched for ZIP End-Of-Central-Directory record.
const ZIP_EOCD_SEARCH_MAX: usize = 65_557;

/// Metadata extracted from a validated Dev Client `.ipa` archive.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DevClientIpaInfo {
    /// Original `.ipa` file path.
    pub ipa_path: PathBuf,
    /// App bundle name inside `Payload/` (for example `MedMate.app`).
    pub app_bundle_name: String,
    /// `CFBundleIdentifier` from `Info.plist`.
    pub bundle_identifier: String,
    /// `CFBundleExecutable` from `Info.plist`.
    pub executable_name: String,
    /// Optional `CFBundleShortVersionString`.
    pub short_version: Option<String>,
    /// Custom deep-link URL schemes declared in `CFBundleURLTypes`.
    pub url_schemes: Vec<String>,
}

/// Inspects and validates a `.ipa` ZIP archive in pure Rust, returning [`DevClientIpaInfo`].
///
/// Rejects missing files, oversized archives, path-traversal entries (`..` or absolute paths),
/// missing `Payload/*.app/Info.plist`, or malformed `Info.plist`.
///
/// # Errors
///
/// Returns [`XdevError`] if any structural, bounds, or plist validation check fails.
pub fn inspect_dev_client_ipa(ipa_path: &Path) -> Result<DevClientIpaInfo, XdevError> {
    if !ipa_path.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("Dev Client IPA not found: {}", ipa_path.display()),
        ));
    }
    let mut file = File::open(ipa_path).map_err(|err| XdevError::io(ipa_path, &err))?;
    let file_len = file
        .metadata()
        .map_err(|err| XdevError::io(ipa_path, &err))?
        .len();
    if file_len > IPA_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("IPA exceeds {IPA_BYTES_MAX} bytes: {}", ipa_path.display()),
        ));
    }

    let (cd_offset, cd_size, entry_count) = locate_zip_central_dir(&mut file, file_len, ipa_path)?;
    let (app_bundle_name, plist_entry) =
        scan_central_dir_for_info_plist(&mut file, cd_offset, cd_size, entry_count, ipa_path)?;
    let plist_bytes = read_zip_entry_bytes(&mut file, &plist_entry, ipa_path)?;
    parse_dev_client_info_plist(ipa_path, app_bundle_name, &plist_bytes)
}

/// Validates and installs a prebuilt Dev Client `.ipa` onto a USB-connected device via `xtool`.
///
/// # Errors
///
/// Returns [`XdevError`] if IPA inspection fails or `xtool install` exits non-zero.
pub fn install_dev_client_ipa(
    ipa_path: &Path,
    xtool_bin: &Path,
) -> Result<DevClientIpaInfo, XdevError> {
    install_dev_client_ipa_for_device(ipa_path, xtool_bin, &DeviceSelector::Auto)
}

/// Validates and installs a prebuilt Dev Client `.ipa` onto `device` via `xtool install [--udid]`.
///
/// # Errors
///
/// Returns [`XdevError`] if IPA inspection fails or `xtool install` exits non-zero.
pub fn install_dev_client_ipa_for_device(
    ipa_path: &Path,
    xtool_bin: &Path,
    device: &DeviceSelector,
) -> Result<DevClientIpaInfo, XdevError> {
    let info = inspect_dev_client_ipa(ipa_path)?;
    if *device == DeviceSelector::GenericBuildOnly {
        return Ok(info);
    }
    let mut cmd = Command::new(xtool_bin);
    cmd.arg("install");
    if let DeviceSelector::Named(udid) = device {
        cmd.arg("--udid").arg(udid);
    }
    let status = cmd
        .arg(ipa_path)
        .stdin(Stdio::null())
        .stdout(crate::toolchain::child_stderr_stdio())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed running {} install: {err}", xtool_bin.display()),
            )
        })?;
    if !status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "xtool install failed for {} (exit status {status})",
                ipa_path.display()
            ),
        ));
    }
    Ok(info)
}

struct ZipEntryLoc {
    compression_method: u16,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

fn locate_zip_central_dir(
    file: &mut File,
    file_len: u64,
    path: &Path,
) -> Result<(u64, usize, u16), XdevError> {
    if file_len < 22 {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("file too small to be a ZIP/IPA archive: {}", path.display()),
        ));
    }
    let tail_len =
        usize::try_from(file_len.min(u64::try_from(ZIP_EOCD_SEARCH_MAX).unwrap_or(65_557)))
            .unwrap_or(22);
    let tail_start = file_len.saturating_sub(u64::try_from(tail_len).unwrap_or(22));
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut pos = tail.len().saturating_sub(22);
    loop {
        if read_le_u32(&tail, pos) == Some(ZIP_EOCD_SIG) {
            let entry_count = read_le_u16(&tail, pos + 10).unwrap_or(0);
            let cd_size = usize::try_from(read_le_u32(&tail, pos + 12).unwrap_or(0)).unwrap_or(0);
            let cd_offset = u64::from(read_le_u32(&tail, pos + 16).unwrap_or(0));
            if cd_size > ZIP_CD_BYTES_MAX
                || cd_offset.saturating_add(u64::try_from(cd_size).unwrap_or(u64::MAX)) > file_len
            {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!(
                        "malformed ZIP central directory bounds in {}",
                        path.display()
                    ),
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

fn scan_central_dir_for_info_plist(
    file: &mut File,
    cd_offset: u64,
    cd_size: usize,
    entry_count: u16,
    path: &Path,
) -> Result<(String, ZipEntryLoc), XdevError> {
    file.seek(SeekFrom::Start(cd_offset))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut cd_buf = vec![0u8; cd_size];
    file.read_exact(&mut cd_buf)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut cursor: usize = 0;
    let mut found: Option<(String, ZipEntryLoc)> = None;

    for _ in 0..entry_count {
        if cursor.saturating_add(46) > cd_buf.len()
            || read_le_u32(&cd_buf, cursor) != Some(ZIP_CD_SIG)
        {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("corrupt ZIP central directory entry in {}", path.display()),
            ));
        }
        let method = read_le_u16(&cd_buf, cursor + 10).unwrap_or(u16::MAX);
        let comp_size = u64::from(read_le_u32(&cd_buf, cursor + 20).unwrap_or(0));
        let uncomp_size = u64::from(read_le_u32(&cd_buf, cursor + 24).unwrap_or(0));
        let name_len = usize::from(read_le_u16(&cd_buf, cursor + 28).unwrap_or(0));
        let extra_len = usize::from(read_le_u16(&cd_buf, cursor + 30).unwrap_or(0));
        let comment_len = usize::from(read_le_u16(&cd_buf, cursor + 32).unwrap_or(0));
        let local_off = u64::from(read_le_u32(&cd_buf, cursor + 42).unwrap_or(0));

        let name_start = cursor + 46;
        let name_end = name_start.saturating_add(name_len);
        let Some(name_bytes) = cd_buf.get(name_start..name_end) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "truncated ZIP entry filename",
            ));
        };
        let entry_name = String::from_utf8_lossy(name_bytes);
        validate_zip_entry_name(&entry_name)?;

        if found.is_none()
            && let Some(app_name) = match_top_level_app_info_plist(&entry_name)
        {
            found = Some((
                app_name.to_owned(),
                ZipEntryLoc {
                    compression_method: method,
                    compressed_size: comp_size,
                    uncompressed_size: uncomp_size,
                    local_header_offset: local_off,
                },
            ));
        }
        cursor = name_end
            .saturating_add(extra_len)
            .saturating_add(comment_len);
    }

    found.ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "IPA archive does not contain Payload/<App>.app/Info.plist: {}",
                path.display()
            ),
        )
    })
}

fn read_zip_entry_bytes(
    file: &mut File,
    entry: &ZipEntryLoc,
    path: &Path,
) -> Result<Vec<u8>, XdevError> {
    if entry.uncompressed_size > u64::try_from(IPA_PLIST_BYTES_MAX).unwrap_or(u64::MAX) {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("Info.plist inside IPA exceeds {IPA_PLIST_BYTES_MAX} bytes"),
        ));
    }
    file.seek(SeekFrom::Start(entry.local_header_offset))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut lh = [0u8; 30];
    file.read_exact(&mut lh)
        .map_err(|err| XdevError::io(path, &err))?;
    if read_le_u32(&lh, 0) != Some(ZIP_LOCAL_SIG) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "invalid ZIP local file header signature for Info.plist",
        ));
    }
    let name_len = u64::from(read_le_u16(&lh, 26).unwrap_or(0));
    let extra_len = u64::from(read_le_u16(&lh, 28).unwrap_or(0));
    let data_start = entry
        .local_header_offset
        .saturating_add(30)
        .saturating_add(name_len)
        .saturating_add(extra_len);
    file.seek(SeekFrom::Start(data_start))
        .map_err(|err| XdevError::io(path, &err))?;

    let comp_len = usize::try_from(entry.compressed_size).unwrap_or(usize::MAX);
    if comp_len > IPA_PLIST_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "compressed Info.plist exceeds safety limit",
        ));
    }
    let mut comp_buf = vec![0u8; comp_len];
    file.read_exact(&mut comp_buf)
        .map_err(|err| XdevError::io(path, &err))?;

    match entry.compression_method {
        0 => Ok(comp_buf),
        8 => {
            let decoder = DeflateDecoder::new(Cursor::new(&comp_buf));
            let mut out = Vec::new();
            decoder
                .take(u64::try_from(IPA_PLIST_BYTES_MAX + 1).unwrap_or(u64::MAX))
                .read_to_end(&mut out)
                .map_err(|err| {
                    XdevError::new(
                        ErrorCode::InvalidManifest,
                        format!("failed inflating Info.plist from IPA: {err}"),
                    )
                })?;
            if out.len() > IPA_PLIST_BYTES_MAX {
                return Err(XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    "inflated Info.plist exceeded safety limit",
                ));
            }
            Ok(out)
        }
        other => Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("unsupported ZIP compression method {other} for Info.plist"),
        )),
    }
}

fn parse_dev_client_info_plist(
    ipa_path: &Path,
    app_bundle_name: String,
    plist_bytes: &[u8],
) -> Result<DevClientIpaInfo, XdevError> {
    let val = Value::from_reader(Cursor::new(plist_bytes)).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "invalid Info.plist inside IPA {}: {err}",
                ipa_path.display()
            ),
        )
    })?;
    let Some(dict) = val.as_dictionary() else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "IPA Info.plist root is not a dictionary",
        ));
    };
    let bundle_identifier = dict
        .get("CFBundleIdentifier")
        .and_then(Value::as_string)
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "IPA Info.plist missing CFBundleIdentifier",
            )
        })?
        .to_owned();
    let executable_name = dict
        .get("CFBundleExecutable")
        .and_then(Value::as_string)
        .map_or_else(
            || app_bundle_name.trim_end_matches(".app").to_owned(),
            str::to_owned,
        );
    let short_version = dict
        .get("CFBundleShortVersionString")
        .and_then(Value::as_string)
        .map(str::to_owned);

    let url_schemes = extract_url_schemes(dict);

    Ok(DevClientIpaInfo {
        ipa_path: ipa_path.to_path_buf(),
        app_bundle_name,
        bundle_identifier,
        executable_name,
        short_version,
        url_schemes,
    })
}

fn extract_url_schemes(dict: &plist::Dictionary) -> Vec<String> {
    let mut url_schemes = Vec::new();
    let Some(types) = dict.get("CFBundleURLTypes").and_then(Value::as_array) else {
        return url_schemes;
    };
    for item in types {
        let Some(schemes) = item
            .as_dictionary()
            .and_then(|d| d.get("CFBundleURLSchemes"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for scheme in schemes {
            if let Some(s) = scheme.as_string() {
                url_schemes.push(s.to_owned());
            }
        }
    }
    url_schemes
}

fn validate_zip_entry_name(name: &str) -> Result<(), XdevError> {
    let p = Path::new(name);
    if p.is_absolute() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("IPA contains absolute path entry: '{name}'"),
        ));
    }
    for comp in p.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("IPA contains path-traversal entry: '{name}'"),
            ));
        }
    }
    Ok(())
}

fn match_top_level_app_info_plist(entry_name: &str) -> Option<&str> {
    let rest = entry_name.strip_prefix("Payload/")?;
    let (app_dir, tail) = rest.split_once('/')?;
    let is_app = Path::new(app_dir)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
    if is_app && tail == "Info.plist" {
        Some(app_dir)
    } else {
        None
    }
}

fn read_le_u16(buf: &[u8], off: usize) -> Option<u16> {
    let b: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(b))
}

fn read_le_u32(buf: &[u8], off: usize) -> Option<u32> {
    let b: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(b))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use tempfile::TempDir;

    use super::*;

    fn build_minimal_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();

        for (name, raw, deflate) in entries {
            let local_offset = u32::try_from(out.len()).unwrap();
            let (method, data): (u16, Vec<u8>) = if *deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(raw).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, (*raw).to_vec())
            };
            let comp_len = u32::try_from(data.len()).unwrap();
            let uncomp_len = u32::try_from(raw.len()).unwrap();
            let name_len = u16::try_from(name.len()).unwrap();

            out.extend_from_slice(&ZIP_LOCAL_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&comp_len.to_le_bytes());
            out.extend_from_slice(&uncomp_len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&data);

            central.extend_from_slice(&ZIP_CD_SIG.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&comp_len.to_le_bytes());
            central.extend_from_slice(&uncomp_len.to_le_bytes());
            central.extend_from_slice(&name_len.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }

        let cd_offset = u32::try_from(out.len()).unwrap();
        let cd_size = u32::try_from(central.len()).unwrap();
        let count = u16::try_from(entries.len()).unwrap();
        out.extend_from_slice(&central);

        out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn inspects_deflated_dev_client_ipa_metadata() {
        let dir = TempDir::new().unwrap();
        let ipa = dir.path().join("MedMate-DevClient.ipa");
        let plist_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.medmate.client</string>
  <key>CFBundleExecutable</key><string>MedMate</string>
  <key>CFBundleShortVersionString</key><string>1.4.0</string>
  <key>CFBundleURLTypes</key><array><dict>
    <key>CFBundleURLSchemes</key><array><string>exp+medmate</string></array>
  </dict></array>
</dict></plist>"#;
        std::fs::write(
            &ipa,
            build_minimal_zip(&[("Payload/MedMate.app/Info.plist", plist_xml, true)]),
        )
        .unwrap();

        let info = inspect_dev_client_ipa(&ipa).unwrap();
        assert_eq!(info.app_bundle_name, "MedMate.app");
        assert_eq!(info.bundle_identifier, "dev.medmate.client");
        assert_eq!(info.executable_name, "MedMate");
        assert_eq!(info.short_version.as_deref(), Some("1.4.0"));
        assert_eq!(info.url_schemes, vec!["exp+medmate"]);
    }

    #[test]
    fn rejects_ipa_with_path_traversal_or_missing_info_plist() {
        let dir = TempDir::new().unwrap();
        let bad = dir.path().join("evil.ipa");
        std::fs::write(&bad, build_minimal_zip(&[("../escape.txt", b"x", false)])).unwrap();
        assert_eq!(
            inspect_dev_client_ipa(&bad).unwrap_err().code(),
            ErrorCode::InvalidManifest
        );

        let empty = dir.path().join("empty.ipa");
        std::fs::write(&empty, build_minimal_zip(&[("README.txt", b"hi", false)])).unwrap();
        assert_eq!(
            inspect_dev_client_ipa(&empty).unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
    }
}
