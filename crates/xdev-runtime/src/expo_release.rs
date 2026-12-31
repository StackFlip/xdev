//! Finalize metadata on unsigned device releases before caching and signing.
use std::path::Path;

use plist::{Dictionary, Value};
use xdev_core::app_extension::app_extension_bundles;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::plist_util::{INFO_PLIST_BYTES_MAX, encode_binary_plist};

use crate::build_common::read_bounded_bytes;

fn read_dict(path: &Path) -> Result<Dictionary, XdevError> {
    let bytes = read_bounded_bytes(path, INFO_PLIST_BYTES_MAX as u64)
        .map_err(|err| XdevError::io(path, &err))?;
    Value::from_reader(std::io::Cursor::new(bytes))
        .ok()
        .and_then(Value::into_dictionary)
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("Expected a plist dictionary at {}", path.display()),
            )
        })
}

fn xcode_digits(version: &str) -> Option<String> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse::<u8>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u8>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u8>().ok()?;
    (major < 100 && minor < 10 && patch < 10 && parts.next().is_none())
        .then(|| format!("{major:02}{minor}{patch}"))
}

fn distribution_fields(bundle: &Path, sdk: &Path) -> Result<Dictionary, XdevError> {
    let mut fields = Dictionary::new();
    fields.insert(
        "DTCompiler".into(),
        "com.apple.compilers.llvm.clang.1_0".into(),
    );
    // Some older Swift SDKs omit Xcode metadata. Never infer a build ID from the SDK version.
    let version = bundle.join("Xcode.app/Contents/version.plist");
    if version.is_file() {
        let xcode = read_dict(&version)?;
        if let Some(build) = xcode.get("ProductBuildVersion").and_then(Value::as_string) {
            fields.insert("DTXcodeBuild".into(), build.into());
        }
        if let Some(code) = xcode
            .get("CFBundleShortVersionString")
            .and_then(Value::as_string)
            .and_then(xcode_digits)
        {
            fields.insert("DTXcode".into(), code.into());
        }
    }
    let system = sdk.join("System/Library/CoreServices/SystemVersion.plist");
    if system.is_file()
        && let Some(build) = read_dict(&system)?
            .get("ProductBuildVersion")
            .and_then(Value::as_string)
    {
        fields.insert("DTPlatformBuild".into(), build.into());
        fields.insert("DTSDKBuild".into(), build.into());
    }
    Ok(fields)
}

pub(crate) fn stamp_release(app: &Path, bundle: &Path, sdk: &Path) -> Result<(), XdevError> {
    let fields = distribution_fields(bundle, sdk)?;
    let root = SafeOutputRoot::open_or_create(app)?;
    let mut paths = vec![root.path().join("Info.plist")];
    for ext in app_extension_bundles(root.path())? {
        paths.push(ext.path.join("Info.plist"));
    }
    for path in paths {
        let path = root.assert_contained(&path)?;
        let mut dict = read_dict(&path)?;
        dict.extend(fields.clone());
        dict.remove("LSMinimumSystemVersion");
        if let Some(Value::Array(services)) = dict.get_mut("NSBonjourServices") {
            services.retain(|service| service.as_string() != Some("_expo._tcp"));
            if services.is_empty() {
                dict.remove("NSBonjourServices");
            }
        }
        root.write_if_changed(&path, &encode_binary_plist(&Value::Dictionary(dict))?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn stamps_device_app_and_extensions_without_dropping_user_services() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let app = root.join("Demo.app");
        let ext = app.join("PlugIns/Share.appex");
        let write = |path: &Path, pairs: &[(&str, Value)]| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let dict = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect();
            Value::Dictionary(dict).to_file_xml(path).unwrap();
        };
        write(
            &root.join("Xcode.app/Contents/version.plist"),
            &[
                ("CFBundleShortVersionString", "27.3".into()),
                ("ProductBuildVersion", "27C47".into()),
            ],
        );
        write(
            &root.join("System/Library/CoreServices/SystemVersion.plist"),
            &[("ProductBuildVersion", "24A99".into())],
        );
        write(
            &app.join("Info.plist"),
            &[
                (
                    "NSBonjourServices",
                    Value::Array(vec!["_expo._tcp".into(), "_printer._tcp".into()]),
                ),
                ("NSLocalNetworkUsageDescription", "Find a printer".into()),
            ],
        );
        write(
            &ext.join("Info.plist"),
            &[("NSBonjourServices", Value::Array(vec!["_expo._tcp".into()]))],
        );
        stamp_release(&app, root, root).unwrap();
        for path in [&app, &ext] {
            let dict = read_dict(&path.join("Info.plist")).unwrap();
            for (key, value) in [
                ("DTXcode", "2730"),
                ("DTXcodeBuild", "27C47"),
                ("DTPlatformBuild", "24A99"),
                ("DTSDKBuild", "24A99"),
                ("DTCompiler", "com.apple.compilers.llvm.clang.1_0"),
            ] {
                assert_eq!(dict.get(key).and_then(Value::as_string), Some(value));
            }
        }
        let main = read_dict(&app.join("Info.plist")).unwrap();
        assert_eq!(
            main.get("NSBonjourServices"),
            Some(&Value::Array(vec!["_printer._tcp".into()]))
        );
        assert!(main.contains_key("NSLocalNetworkUsageDescription"));
        assert!(
            !read_dict(&ext.join("Info.plist"))
                .unwrap()
                .contains_key("NSBonjourServices")
        );
        assert_eq!(xcode_digits("16.2.1").as_deref(), Some("1621"));
        assert_eq!(xcode_digits("bogus"), None);
    }
}
