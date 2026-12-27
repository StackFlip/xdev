//! Prebuilt Dev Client fast-path inspector and USB installer (ADR-003).
//!
//! Validates `.ipa` ZIP central directories in pure Rust (zero `unsafe`, zero extra ZIP crate),
//! extracts `Payload/<App>.app/Info.plist` with bounded reads, verifies path-traversal safety,
//! and installs the Dev Client via `xtool install` before starting Metro.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use plist::Value;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::DeviceSelector;

pub use xdev_core::release::IPA_BYTES_MAX;

use crate::build_common::install_with_retry;
use crate::toolchain::EnvSnapshot;
use crate::xtool_install::XtoolInstallContext;

/// Metadata extracted from a validated Dev Client archive or app.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DevClientIpaInfo {
    /// Installable IPA or resolved app path (legacy JSON field name).
    pub ipa_path: PathBuf,
    /// App bundle name inside `Payload/` (for example `Harbour.app`).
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
    let (app_bundle_name, plist_bytes) = xdev_core::release::read_ipa_info_plist(ipa_path)?;
    parse_dev_client_info_plist(ipa_path, app_bundle_name, &plist_bytes)
}

pub(crate) fn inspect_dev_client(input: &Path) -> Result<DevClientIpaInfo, XdevError> {
    let Some(app) = crate::simctl::resolve_dev_client_app(input)? else {
        return inspect_dev_client_ipa(input);
    };
    let name = app
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| XdevError::new(ErrorCode::InvalidArgument, "invalid Dev Client app name"))?;
    let path = app.join("Info.plist");
    let bytes = crate::build_common::read_bounded_bytes(
        &path,
        xdev_core::plist_util::INFO_PLIST_BYTES_MAX as u64,
    )
    .map_err(|err| XdevError::io(&path, &err))?;
    parse_dev_client_info_plist(&app, name.to_owned(), &bytes)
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
    let env = EnvSnapshot::default();
    let ctx = XtoolInstallContext::new(xtool_bin, "", &env);
    install_with_retry(&ctx, &info.ipa_path, device)?;
    Ok(info)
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
                "invalid Info.plist in Dev Client {}: {err}",
                ipa_path.display()
            ),
        )
    })?;
    let Some(dict) = val.as_dictionary() else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Dev Client Info.plist root is not a dictionary",
        ));
    };
    let bundle_identifier = dict
        .get("CFBundleIdentifier")
        .and_then(Value::as_string)
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "Dev Client Info.plist missing CFBundleIdentifier",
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
    if Path::new(&executable_name).file_name() != Some(executable_name.as_ref()) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "CFBundleExecutable must be a filename",
        ));
    }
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

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use tempfile::TempDir;

    use super::*;

    const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
    const ZIP_CD_SIG: u32 = 0x0201_4b50;
    const ZIP_LOCAL_SIG: u32 = 0x0403_4b50;

    fn build_minimal_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();

        for (name, raw, deflate) in entries {
            let mut crc = flate2::Crc::new();
            crc.update(raw);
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
            out.extend_from_slice(&crc.sum().to_le_bytes());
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
            central.extend_from_slice(&crc.sum().to_le_bytes());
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
        let ipa = dir.path().join("Harbour-DevClient.ipa");
        let plist_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.harbour.client</string>
  <key>CFBundleExecutable</key><string>Harbour</string>
  <key>CFBundleShortVersionString</key><string>1.4.0</string>
  <key>CFBundleURLTypes</key><array><dict>
    <key>CFBundleURLSchemes</key><array><string>exp+harbour</string></array>
  </dict></array>
</dict></plist>"#;
        std::fs::write(
            &ipa,
            build_minimal_zip(&[("Payload/Harbour.app/Info.plist", plist_xml, true)]),
        )
        .unwrap();

        let info = inspect_dev_client_ipa(&ipa).unwrap();
        assert_eq!(info.app_bundle_name, "Harbour.app");
        assert_eq!(info.bundle_identifier, "com.example.harbour.client");
        assert_eq!(info.executable_name, "Harbour");
        assert_eq!(info.short_version.as_deref(), Some("1.4.0"));
        assert_eq!(info.url_schemes, vec!["exp+harbour"]);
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

    #[test]
    fn rejects_ambiguous_paths_and_tampered_plist() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("Demo.ipa");
        let name = "Payload/Demo.app/Info.plist";
        let plist =
            br"<plist><dict><key>CFBundleIdentifier</key><string>demo</string></dict></plist>";
        let mut tampered = build_minimal_zip(&[(name, plist, false)]);
        tampered[30 + name.len() + 50] ^= 1;
        let mut mismatch = build_minimal_zip(&[(name, plist, false)]);
        mismatch[30] = b'/';
        for archive in [
            tampered,
            mismatch,
            build_minimal_zip(&[(name, plist, true), (name, plist, false)]),
            build_minimal_zip(&[
                (name, plist, true),
                ("Payload/Other.app/Info.plist", plist, true),
            ]),
            build_minimal_zip(&[(name, plist, true), ("..\\escape", b"data", false)]),
        ] {
            std::fs::write(&path, archive).unwrap();
            assert!(inspect_dev_client_ipa(&path).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_dev_client_install_reports_the_fix() {
        let dir = TempDir::new().unwrap();
        let ipa_path = dir.path().join("Dev.ipa");
        let plist = b"<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.dev</string><key>CFBundleExecutable</key><string>Dev</string></dict></plist>";
        let ipa = build_minimal_zip(&[("Payload/Dev.app/Info.plist", plist, false)]);
        std::fs::write(&ipa_path, ipa).unwrap();
        let xtool = dir.path().join("xtool");
        std::fs::write(
            &xtool,
            "#!/bin/sh\necho 'Error: the device is locked' >&2\nexit 1\n",
        )
        .unwrap();
        crate::test_support::make_executable(&xtool).unwrap();
        let err = install_dev_client_ipa(&ipa_path, &xtool).unwrap_err();
        assert!(err.message().contains("the device is locked"), "{err}");
        assert!(err.hint().unwrap().contains("unlock the device"), "{err}");
    }
}
