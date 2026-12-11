//! Iterative `Info.plist` variable expansion and Apple bundle metadata builders.
//!
//! Handles nested Xcode settings such as `$(PRODUCT_MODULE_NAME)` inside SDK 58's
//! `UIApplicationSceneManifest`, `UIDeviceFamily` normalization, and the Linux `UILaunchScreen`
//! fallback (where `ibtool` is unavailable).

use std::collections::BTreeMap;
use std::io::Cursor;

use plist::{Dictionary, Value};

use crate::error::{ErrorCode, XdevError};

/// Maximum plist tree nodes visited during iterative variable expansion.
pub const PLIST_NODES_MAX: usize = 16_384;

/// Maximum input bytes accepted for an `Info.plist` (4 MiB).
pub const INFO_PLIST_BYTES_MAX: usize = 4 * 1024 * 1024;

/// Expands all `$(VAR_NAME)` Xcode build settings anywhere inside `root` without recursion.
///
/// # Errors
///
/// Returns [`XdevError`] when a string contains an unknown `$(VAR_NAME)`, an unterminated
/// placeholder, or the plist exceeds [`PLIST_NODES_MAX`] nodes.
pub fn expand_plist_variables(
    root: &mut Value,
    variables: &BTreeMap<String, String>,
) -> Result<(), XdevError> {
    let mut stack: Vec<&mut Value> = vec![root];
    let mut visited: usize = 0;

    while let Some(node) = stack.pop() {
        visited = visited.saturating_add(1);
        if visited > PLIST_NODES_MAX {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("Info.plist exceeds node limit of {PLIST_NODES_MAX}"),
            ));
        }
        match node {
            Value::String(text) => {
                *text = expand_xcode_vars(text, variables)?;
            }
            Value::Array(items) => {
                for item in items {
                    stack.push(item);
                }
            }
            Value::Dictionary(dict) => {
                for (_, item) in dict {
                    stack.push(item);
                }
            }
            _ => {}
        }
    }

    Ok(())
}

/// Parses an iOS `Info.plist`, expands nested Xcode settings, sets `UIDeviceFamily`,
/// replaces `UILaunchStoryboardName` with an empty `UILaunchScreen` dict for Linux builds,
/// and serializes clean XML plist bytes.
///
/// # Errors
///
/// Returns [`XdevError`] on oversized input, malformed plist XML/binary, non-dictionary root,
/// or unresolved `$(VAR)` build settings.
pub fn prepare_ios_info_plist(
    raw_plist: &[u8],
    variables: &BTreeMap<String, String>,
    device_family: &[i64],
) -> Result<Vec<u8>, XdevError> {
    if raw_plist.len() > INFO_PLIST_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("Info.plist exceeds {INFO_PLIST_BYTES_MAX} bytes"),
        ));
    }

    let mut value = Value::from_reader(Cursor::new(raw_plist)).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed parsing Info.plist: {err}"),
        )
    })?;

    expand_plist_variables(&mut value, variables)?;

    let Some(dict) = value.as_dictionary_mut() else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Info.plist root must be a dictionary",
        ));
    };

    if !device_family.is_empty() {
        let family_values: Vec<Value> = device_family
            .iter()
            .map(|id| Value::Integer((*id).into()))
            .collect();
        dict.insert("UIDeviceFamily".to_owned(), Value::Array(family_values));
    }

    dict.remove("UILaunchStoryboardName");
    dict.insert(
        "UILaunchScreen".to_owned(),
        Value::Dictionary(Dictionary::new()),
    );

    encode_xml_plist(&value)
}

/// Builds a minimal XML `Info.plist` for resource bundles (`BNDL`) or frameworks (`FMWK`).
///
/// # Errors
///
/// Returns [`XdevError`] if XML serialization fails.
pub fn build_bundle_info_plist(
    bundle_id: &str,
    name: &str,
    package_type: &str,
    executable: Option<&str>,
    minimum_os_version: Option<&str>,
) -> Result<Vec<u8>, XdevError> {
    let mut dict = Dictionary::new();
    dict.insert(
        "CFBundleIdentifier".to_owned(),
        Value::String(bundle_id.to_owned()),
    );
    dict.insert("CFBundleName".to_owned(), Value::String(name.to_owned()));
    dict.insert(
        "CFBundlePackageType".to_owned(),
        Value::String(package_type.to_owned()),
    );
    dict.insert("CFBundleVersion".to_owned(), Value::String("1".to_owned()));
    if let Some(exec) = executable {
        dict.insert(
            "CFBundleExecutable".to_owned(),
            Value::String(exec.to_owned()),
        );
        dict.insert(
            "CFBundleShortVersionString".to_owned(),
            Value::String("1.0".to_owned()),
        );
    }
    if let Some(min_os) = minimum_os_version {
        dict.insert(
            "MinimumOSVersion".to_owned(),
            Value::String(min_os.to_owned()),
        );
    }
    encode_xml_plist(&Value::Dictionary(dict))
}

/// Builds a minimal arm64 iOS `XCFramework` `Info.plist` (for example for `ExpoModulesJSI`).
///
/// # Errors
///
/// Returns [`XdevError`] if XML serialization fails.
pub fn build_xcframework_info_plist(framework_name: &str) -> Result<Vec<u8>, XdevError> {
    let mut library = Dictionary::new();
    library.insert(
        "LibraryIdentifier".to_owned(),
        Value::String("ios-arm64".to_owned()),
    );
    library.insert(
        "LibraryPath".to_owned(),
        Value::String(format!("{framework_name}.framework")),
    );
    library.insert(
        "SupportedArchitectures".to_owned(),
        Value::Array(vec![Value::String("arm64".to_owned())]),
    );
    library.insert(
        "SupportedPlatform".to_owned(),
        Value::String("ios".to_owned()),
    );

    let mut root = Dictionary::new();
    root.insert(
        "CFBundlePackageType".to_owned(),
        Value::String("XFWK".to_owned()),
    );
    root.insert(
        "XCFrameworkFormatVersion".to_owned(),
        Value::String("1.0".to_owned()),
    );
    root.insert(
        "AvailableLibraries".to_owned(),
        Value::Array(vec![Value::Dictionary(library)]),
    );
    encode_xml_plist(&Value::Dictionary(root))
}

/// Serializes a `plist::Value` as formatted XML plist bytes ending with a newline.
///
/// # Errors
///
/// Returns [`XdevError`] if XML plist serialization fails.
pub fn encode_xml_plist(value: &Value) -> Result<Vec<u8>, XdevError> {
    let mut out = Vec::new();
    value.to_writer_xml(&mut out).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed serializing XML plist: {err}"),
        )
    })?;
    out.push(b'\n');
    Ok(out)
}

fn expand_xcode_vars(raw: &str, variables: &BTreeMap<String, String>) -> Result<String, XdevError> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;

    while let Some(start) = rest.find("$(") {
        if let Some(prefix) = rest.get(..start) {
            out.push_str(prefix);
        }
        let Some(after_open) = rest.get(start + 2..) else {
            break;
        };
        let Some(end) = after_open.find(')') else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("unterminated Xcode setting placeholder in Info.plist: '{raw}'"),
            ));
        };
        let key = after_open.get(..end).unwrap_or("");
        let Some(value) = variables.get(key) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("unresolved Xcode setting '$({key})' in Info.plist"),
            ));
        };
        out.push_str(value);
        rest = after_open.get(end + 1..).unwrap_or("");
    }

    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_INFO_PLIST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>$(EXECUTABLE_NAME)</string>
  <key>UILaunchStoryboardName</key>
  <string>SplashScreen</string>
  <key>UIApplicationSceneManifest</key>
  <dict>
    <key>UISceneConfigurations</key>
    <dict>
      <key>UIWindowSceneSessionRoleApplication</key>
      <array>
        <dict>
          <key>UISceneDelegateClassName</key>
          <string>$(PRODUCT_MODULE_NAME).SceneDelegate</string>
        </dict>
      </array>
    </dict>
  </dict>
</dict>
</plist>"#;

    #[test]
    fn expands_nested_scene_delegate_and_sets_linux_launch_screen() {
        let vars = BTreeMap::from([
            ("EXECUTABLE_NAME".to_owned(), "MedMate".to_owned()),
            ("PRODUCT_MODULE_NAME".to_owned(), "MedMate".to_owned()),
        ]);
        let rendered = prepare_ios_info_plist(SAMPLE_INFO_PLIST, &vars, &[1]).unwrap();
        let parsed = Value::from_reader(Cursor::new(&rendered)).unwrap();
        let dict = parsed.as_dictionary().unwrap();

        assert_eq!(
            dict.get("CFBundleExecutable").and_then(Value::as_string),
            Some("MedMate")
        );
        assert!(dict.get("UILaunchStoryboardName").is_none());
        assert!(
            dict.get("UILaunchScreen")
                .and_then(Value::as_dictionary)
                .is_some()
        );
        let family = dict
            .get("UIDeviceFamily")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(family.len(), 1);
        assert_eq!(family[0].as_signed_integer(), Some(1));

        let scene =
            dict["UIApplicationSceneManifest"].as_dictionary().unwrap()["UISceneConfigurations"]
                .as_dictionary()
                .unwrap()["UIWindowSceneSessionRoleApplication"]
                .as_array()
                .unwrap()[0]
                .as_dictionary()
                .unwrap()["UISceneDelegateClassName"]
                .as_string();
        assert_eq!(scene, Some("MedMate.SceneDelegate"));
    }

    #[test]
    fn rejects_unresolved_xcode_variable() {
        let err = prepare_ios_info_plist(SAMPLE_INFO_PLIST, &BTreeMap::new(), &[1]).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);
    }

    #[test]
    fn builds_valid_bundle_and_xcframework_plists() {
        let bndl =
            build_bundle_info_plist("org.expo.EXUpdates", "EXUpdates", "BNDL", None, None).unwrap();
        let parsed = Value::from_reader(Cursor::new(&bndl)).unwrap();
        assert_eq!(
            parsed
                .as_dictionary()
                .unwrap()
                .get("CFBundlePackageType")
                .and_then(Value::as_string),
            Some("BNDL")
        );

        let xfwk = build_xcframework_info_plist("ExpoModulesJSI").unwrap();
        let parsed_x = Value::from_reader(Cursor::new(&xfwk)).unwrap();
        assert_eq!(
            parsed_x
                .as_dictionary()
                .unwrap()
                .get("CFBundlePackageType")
                .and_then(Value::as_string),
            Some("XFWK")
        );
    }
}
