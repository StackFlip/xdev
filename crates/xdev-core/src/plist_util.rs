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
    prepare_ios_info_plist_with_launch_storyboard(raw_plist, variables, device_family, None)
}

/// Parses an iOS `Info.plist`, expands nested Xcode settings, sets `UIDeviceFamily`, and
/// either retains/sets `UILaunchStoryboardName` when a compiled `.storyboardc` name is provided
/// or replaces it with an empty `UILaunchScreen` dictionary when `compiled_storyboard_name` is
/// `None`.
///
/// # Errors
///
/// Returns [`XdevError`] on oversized input, malformed plist XML/binary, non-dictionary root,
/// or unresolved `$(VAR)` build settings.
pub fn prepare_ios_info_plist_with_launch_storyboard(
    raw_plist: &[u8],
    variables: &BTreeMap<String, String>,
    device_family: &[i64],
    compiled_storyboard_name: Option<&str>,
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

    if let Some(sb_name) = compiled_storyboard_name.filter(|s| !s.is_empty()) {
        dict.insert(
            "UILaunchStoryboardName".to_owned(),
            Value::String(sb_name.to_owned()),
        );
    } else {
        dict.remove("UILaunchStoryboardName");
        dict.insert(
            "UILaunchScreen".to_owned(),
            Value::Dictionary(Dictionary::new()),
        );
    }

    encode_xml_plist(&value)
}

fn parse_plist_dict_value(raw_plist: &[u8]) -> Result<Value, XdevError> {
    if raw_plist.len() > INFO_PLIST_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("Info.plist exceeds {INFO_PLIST_BYTES_MAX} bytes"),
        ));
    }
    let value = Value::from_reader(Cursor::new(raw_plist)).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed parsing Info.plist: {err}"),
        )
    })?;
    if value.as_dictionary().is_none() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Info.plist root must be a dictionary",
        ));
    }
    Ok(value)
}

/// Stamps `DTPlatformName`, `DTPlatformVersion`, and `DTSDKName` onto an XML or binary iOS
/// `Info.plist` when `sdk_version` is non-empty, matching Xcode's SDK metadata.
///
/// # Errors
///
/// Returns [`XdevError`] if `raw_plist` exceeds [`INFO_PLIST_BYTES_MAX`] or fails plist parsing.
pub fn stamp_ios_sdk_info_plist(
    raw_plist: &[u8],
    sdk_version: &str,
    is_simulator: bool,
) -> Result<Vec<u8>, XdevError> {
    let trimmed = sdk_version.trim();
    if trimmed.is_empty() {
        return Ok(raw_plist.to_vec());
    }
    let mut value = parse_plist_dict_value(raw_plist)?;
    let Some(dict) = value.as_dictionary_mut() else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Info.plist root must be a dictionary",
        ));
    };
    let platform_name = if is_simulator {
        "iphonesimulator"
    } else {
        "iphoneos"
    };
    dict.insert(
        "DTPlatformName".to_owned(),
        Value::String(platform_name.to_owned()),
    );
    dict.insert(
        "DTPlatformVersion".to_owned(),
        Value::String(trimmed.to_owned()),
    );
    dict.insert(
        "DTSDKName".to_owned(),
        Value::String(format!("{platform_name}{trimmed}")),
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
    build_xcframework_info_plist_for_slice(framework_name, "ios-arm64", "arm64", false)
}

/// Builds a single-slice `XCFramework` `Info.plist` for device or simulator slices.
///
/// # Errors
///
/// Returns [`XdevError`] if XML serialization fails.
pub fn build_xcframework_info_plist_for_slice(
    framework_name: &str,
    library_id: &str,
    arch: &str,
    is_simulator: bool,
) -> Result<Vec<u8>, XdevError> {
    let mut library = Dictionary::new();
    library.insert(
        "LibraryIdentifier".to_owned(),
        Value::String(library_id.to_owned()),
    );
    library.insert(
        "LibraryPath".to_owned(),
        Value::String(format!("{framework_name}.framework")),
    );
    library.insert(
        "SupportedArchitectures".to_owned(),
        Value::Array(vec![Value::String(arch.to_owned())]),
    );
    library.insert(
        "SupportedPlatform".to_owned(),
        Value::String("ios".to_owned()),
    );
    if is_simulator {
        library.insert(
            "SupportedPlatformVariant".to_owned(),
            Value::String("simulator".to_owned()),
        );
    }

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

/// Patches a compiled `.app/Info.plist` for iOS Simulator compatibility (`iphonesimulator`
/// platform keys, plus stripping hardcoded `arm64` from `UIRequiredDeviceCapabilities` on
/// `x86_64`).
///
/// # Errors
///
/// Returns [`XdevError`] if parsing or serializing `raw_plist` fails.
pub fn patch_simulator_app_info_plist(
    raw_plist: &[u8],
    is_x86_64: bool,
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
    let Some(dict) = value.as_dictionary_mut() else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Info.plist root must be a dictionary",
        ));
    };

    dict.insert(
        "DTPlatformName".to_owned(),
        Value::String("iphonesimulator".to_owned()),
    );
    dict.insert(
        "CFBundleSupportedPlatforms".to_owned(),
        Value::Array(vec![Value::String("iPhoneSimulator".to_owned())]),
    );
    if !dict.contains_key("CFBundlePackageType") {
        dict.insert(
            "CFBundlePackageType".to_owned(),
            Value::String("APPL".to_owned()),
        );
    }
    if !dict.contains_key("LSRequiresIPhoneOS") {
        dict.insert("LSRequiresIPhoneOS".to_owned(), Value::Boolean(true));
    }

    if is_x86_64 {
        strip_arm64_device_capability(dict);
    }
    encode_binary_plist(&value)
}

/// Converts an XML or binary `Info.plist` dictionary into binary plist (`bplist00`) bytes.
///
/// Returns existing bytes unchanged when already formatted as `bplist00`.
///
/// # Errors
///
/// Returns [`XdevError`] when `raw_plist` exceeds [`INFO_PLIST_BYTES_MAX`], is malformed, has a
/// non-dictionary root, or fails binary serialization.
pub fn convert_info_plist_to_binary(raw_plist: &[u8]) -> Result<Vec<u8>, XdevError> {
    let value = parse_plist_dict_value(raw_plist)?;
    if raw_plist.starts_with(b"bplist00") {
        return Ok(raw_plist.to_vec());
    }
    encode_binary_plist(&value)
}

fn strip_arm64_device_capability(dict: &mut Dictionary) {
    let remove_key = match dict.get_mut("UIRequiredDeviceCapabilities") {
        Some(Value::Array(items)) => {
            items.retain(|v| !matches!(v.as_string(), Some("arm64" | "arm64e")));
            items.is_empty()
        }
        Some(Value::Dictionary(caps)) => {
            caps.remove("arm64");
            caps.remove("arm64e");
            caps.is_empty()
        }
        _ => false,
    };
    if remove_key {
        dict.remove("UIRequiredDeviceCapabilities");
    }
}

/// Serializes a `plist::Value` as binary plist (`bplist00`) bytes.
///
/// # Errors
///
/// Returns [`XdevError`] if binary plist serialization fails.
pub fn encode_binary_plist(value: &Value) -> Result<Vec<u8>, XdevError> {
    let mut out = Vec::new();
    value.to_writer_binary(&mut out).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed serializing binary plist: {err}"),
        )
    })?;
    Ok(out)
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
    fn preserves_compiled_launch_storyboard_name_when_provided() {
        let vars = BTreeMap::from([
            ("EXECUTABLE_NAME".to_owned(), "MedMate".to_owned()),
            ("PRODUCT_MODULE_NAME".to_owned(), "MedMate".to_owned()),
        ]);
        let rendered = prepare_ios_info_plist_with_launch_storyboard(
            SAMPLE_INFO_PLIST,
            &vars,
            &[1],
            Some("SplashScreen"),
        )
        .unwrap();
        let parsed = Value::from_reader(Cursor::new(&rendered)).unwrap();
        let dict = parsed.as_dictionary().unwrap();
        assert_eq!(
            dict.get("UILaunchStoryboardName")
                .and_then(Value::as_string),
            Some("SplashScreen")
        );
        assert!(dict.get("UILaunchScreen").is_none());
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

        let sim_xfwk = build_xcframework_info_plist_for_slice(
            "ExpoModulesJSI",
            "ios-x86_64-simulator",
            "x86_64",
            true,
        )
        .unwrap();
        let parsed_sim_x = Value::from_reader(Cursor::new(&sim_xfwk)).unwrap();
        let lib = parsed_sim_x.as_dictionary().unwrap()["AvailableLibraries"]
            .as_array()
            .unwrap()[0]
            .as_dictionary()
            .unwrap();
        assert_eq!(
            lib.get("SupportedPlatformVariant")
                .and_then(Value::as_string),
            Some("simulator")
        );
        assert_eq!(
            lib.get("SupportedArchitectures")
                .unwrap()
                .as_array()
                .unwrap()[0]
                .as_string(),
            Some("x86_64")
        );
    }

    #[test]
    fn patches_simulator_info_plist_and_strips_arm64_for_x86_64() {
        let input = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>MusicApp</string>
  <key>CFBundleSupportedPlatforms</key><array><string>iPhoneOS</string></array>
  <key>UIRequiredDeviceCapabilities</key><array><string>arm64</string><string>armv7</string></array>
</dict></plist>"#;
        let patched = patch_simulator_app_info_plist(input, true).unwrap();
        assert!(patched.starts_with(b"bplist00"));
        let parsed = Value::from_reader(Cursor::new(&patched)).unwrap();
        let dict = parsed.as_dictionary().unwrap();
        assert_eq!(
            dict.get("DTPlatformName").and_then(Value::as_string),
            Some("iphonesimulator")
        );
        assert_eq!(
            dict.get("CFBundleSupportedPlatforms")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_string),
            Some("iPhoneSimulator")
        );
        let caps = dict["UIRequiredDeviceCapabilities"].as_array().unwrap();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].as_string(), Some("armv7"));

        // On arm64 simulator, keep UIRequiredDeviceCapabilities intact.
        let patched_arm = patch_simulator_app_info_plist(input, false).unwrap();
        let parsed_arm = Value::from_reader(Cursor::new(&patched_arm)).unwrap();
        let caps_arm = parsed_arm.as_dictionary().unwrap()["UIRequiredDeviceCapabilities"]
            .as_array()
            .unwrap();
        assert_eq!(caps_arm.len(), 2);
    }

    #[test]
    fn stamps_ios_sdk_info_plist_metadata_for_device_and_simulator() {
        let input = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>T3Code</string>
</dict></plist>"#;

        assert_eq!(
            stamp_ios_sdk_info_plist(input, "   ", false).unwrap(),
            input
        );

        let dev_bytes = stamp_ios_sdk_info_plist(input, "27.0", false).unwrap();
        let dev_doc = Value::from_reader(Cursor::new(&dev_bytes)).unwrap();
        let dev_dict = dev_doc.as_dictionary().unwrap();
        assert_eq!(
            dev_dict.get("DTPlatformName").and_then(Value::as_string),
            Some("iphoneos")
        );
        assert_eq!(
            dev_dict.get("DTPlatformVersion").and_then(Value::as_string),
            Some("27.0")
        );
        assert_eq!(
            dev_dict.get("DTSDKName").and_then(Value::as_string),
            Some("iphoneos27.0")
        );

        let sim_bytes = stamp_ios_sdk_info_plist(input, "27.0", true).unwrap();
        let sim_doc = Value::from_reader(Cursor::new(&sim_bytes)).unwrap();
        let sim_dict = sim_doc.as_dictionary().unwrap();
        assert_eq!(
            sim_dict.get("DTPlatformName").and_then(Value::as_string),
            Some("iphonesimulator")
        );
        assert_eq!(
            sim_dict.get("DTPlatformVersion").and_then(Value::as_string),
            Some("27.0")
        );
        assert_eq!(
            sim_dict.get("DTSDKName").and_then(Value::as_string),
            Some("iphonesimulator27.0")
        );
    }

    #[test]
    fn converts_xml_info_plist_to_binary_and_is_idempotent() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.expo.Payments</string>
  <key>CFBundleExecutable</key><string>BareExpo</string>
</dict></plist>"#;

        let binary = convert_info_plist_to_binary(xml).unwrap();
        assert!(binary.starts_with(b"bplist00"));

        let parsed = Value::from_reader(Cursor::new(&binary)).unwrap();
        let dict = parsed.as_dictionary().unwrap();
        assert_eq!(
            dict.get("CFBundleIdentifier").and_then(Value::as_string),
            Some("dev.expo.Payments")
        );
        assert_eq!(
            dict.get("CFBundleExecutable").and_then(Value::as_string),
            Some("BareExpo")
        );

        let second = convert_info_plist_to_binary(&binary).unwrap();
        assert_eq!(second, binary);

        let non_dict = b"<plist version=\"1.0\"><array><string>bad</string></array></plist>";
        let err = convert_info_plist_to_binary(non_dict).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);
    }
}
