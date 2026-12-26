//! Xcode build-setting expansion, `Info.plist`, and entitlements of App Extension targets.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::Path;

use plist::{Dictionary, Value};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::plist_util::{
    INFO_PLIST_BYTES_MAX, PLIST_NODES_MAX, encode_xml_plist, stamp_ios_sdk_info_plist,
};

use crate::build_common::LinuxBuildTarget;

const EXPANSION_PASSES_MAX: usize = 8;
const EXPANDED_BYTES_MAX: usize = 64 * 1024;
const INFOPLIST_KEY_PREFIX: &str = "INFOPLIST_KEY_";
/// Team prefix that simulator signatures use in place of a real team.
const SIMULATOR_IDENTIFIER_PREFIX: &str = "0000000000.";
/// Settings that only exist once a signing identity is chosen. `xtool` fills in the team itself.
const SIGNING_SETTINGS: [&str; 2] = ["AppIdentifierPrefix", "TeamIdentifierPrefix"];

/// Merged project and target build settings that expand `$(NAME)` and `${NAME}` references.
#[derive(Debug, Clone, Default)]
pub(crate) struct BuildSettings(BTreeMap<String, String>);

impl BuildSettings {
    pub(crate) const fn new(settings: BTreeMap<String, String>) -> Self {
        Self(settings)
    }

    pub(crate) fn set(&mut self, name: &str, value: &str) {
        self.0.insert(name.to_owned(), value.to_owned());
    }

    pub(crate) fn set_default(&mut self, name: &str, value: &str) {
        if self.get(name).is_none() {
            self.set(name, value);
        }
    }

    /// Returns the expanded, non-empty value of `name`.
    pub(crate) fn get(&self, name: &str) -> Option<String> {
        let value = self.expand(self.0.get(name)?);
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    /// Expands every known reference in `text`, including nested ones. Unknown references stay.
    pub(crate) fn expand(&self, text: &str) -> String {
        Self::expand_with(text, |reference| self.resolve(reference))
    }

    fn expand_with(text: &str, resolve: impl Fn(&str) -> Option<String>) -> String {
        let mut current = text.to_owned();
        for _ in 0..EXPANSION_PASSES_MAX {
            let next = expand_innermost(&current, &resolve);
            if next == current || next.len() > EXPANDED_BYTES_MAX {
                break;
            }
            current = next;
        }
        current
    }

    fn resolve(&self, reference: &str) -> Option<String> {
        let (name, modifiers) = reference.split_once(':').unwrap_or((reference, ""));
        let raw = self.0.get(name)?;
        if modifiers.is_empty() {
            return Some(raw.clone());
        }
        // A modifier applies to the final value, so references in it are expanded first.
        let mut value = Self::expand_with(raw, |nested| self.0.get(nested).cloned());
        for modifier in modifiers.split(':') {
            value = match modifier {
                "c99extidentifier" | "identifier" => c99_identifier(&value),
                "rfc1034identifier" => map_non_alphanumeric(&value, '-', &['-', '.']),
                "lower" => value.to_lowercase(),
                "upper" => value.to_uppercase(),
                _ => return None,
            };
        }
        Some(value)
    }
}

/// Replaces each reference that contains no other one, so nested references resolve inside out.
fn expand_innermost(text: &str, resolve: &impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, open, after)) = split_reference(rest) {
        out.push_str(before);
        let close = if open == "$(" { ')' } else { '}' };
        let body = after.split_once(close);
        match body {
            Some((name, tail)) if split_reference(name).is_none() => {
                match resolve(name) {
                    Some(value) => out.push_str(&value),
                    None => out.extend([open, name, &close.to_string()]),
                }
                rest = tail;
            }
            _ => {
                out.push_str(open);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Splits `text` around its first `$(` or `${`.
fn split_reference(text: &str) -> Option<(&str, &str, &str)> {
    let start = text
        .match_indices('$')
        .map(|(index, _)| index)
        .find(|index| {
            text.get(index + 1..)
                .is_some_and(|tail| tail.starts_with(['(', '{']))
        })?;
    let (before, reference) = text.split_at_checked(start)?;
    let (open, after) = reference.split_at_checked(2)?;
    Some((before, open, after))
}

fn map_non_alphanumeric(text: &str, replacement: char, keep: &[char]) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || keep.contains(&ch) {
                ch
            } else {
                replacement
            }
        })
        .collect()
}

/// Turns a target name into a valid Swift module name, as Xcode does for `PRODUCT_MODULE_NAME`.
pub(crate) fn c99_identifier(name: &str) -> String {
    let mapped = map_non_alphanumeric(name, '_', &['_']);
    if mapped.starts_with(|ch: char| ch.is_ascii_digit()) {
        format!("_{mapped}")
    } else {
        mapped
    }
}

/// Values that identify one built extension.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExtensionIdentity<'a> {
    /// Xcode target name, shown to the user when nothing else is configured.
    pub target_name: &'a str,
    pub product: &'a str,
    pub bundle_id: &'a str,
    pub deployment_target: &'a str,
}

/// Expands an extension's `Info.plist` and adds what Xcode would generate.
///
/// # Errors
///
/// Returns [`XdevError`] when the plist is malformed, uses an unknown build setting, or declares no
/// extension point.
pub(crate) fn render_extension_info_plist(
    raw: Option<&[u8]>,
    settings: &BuildSettings,
    identity: ExtensionIdentity<'_>,
    target: LinuxBuildTarget,
    sdk_version: &str,
) -> Result<Vec<u8>, XdevError> {
    let context = format!("Info.plist of {}", identity.target_name);
    let mut root = match raw {
        Some(raw) => parse_dictionary(raw, &context)?,
        None => Dictionary::new(),
    };
    expand_dictionary(&mut root, settings, &context)?;
    reject_unresolved(&root, &context)?;
    if !root.contains_key("NSExtension") && !root.contains_key("EXAppExtensionAttributes") {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("{context} declares no NSExtension, so iOS could not load the extension"),
        ));
    }

    for (key, value) in [
        ("CFBundleIdentifier", identity.bundle_id),
        ("CFBundleExecutable", identity.product),
        ("CFBundlePackageType", "XPC!"),
    ] {
        root.insert(key.to_owned(), Value::String(value.to_owned()));
    }
    insert_generated_keys(&mut root, settings);
    let setting =
        |name: &str, fallback: &str| settings.get(name).unwrap_or_else(|| fallback.to_owned());
    for (key, value) in [
        ("CFBundleName", identity.product.to_owned()),
        ("CFBundleDisplayName", identity.target_name.to_owned()),
        ("CFBundleInfoDictionaryVersion", "6.0".to_owned()),
        (
            "CFBundleDevelopmentRegion",
            setting("DEVELOPMENT_LANGUAGE", "en"),
        ),
        (
            "CFBundleShortVersionString",
            setting("MARKETING_VERSION", "1.0"),
        ),
        ("CFBundleVersion", setting("CURRENT_PROJECT_VERSION", "1")),
        ("MinimumOSVersion", identity.deployment_target.to_owned()),
    ] {
        insert_absent(&mut root, key, Value::String(value));
    }
    let platform = if target.is_simulator() {
        "iPhoneSimulator"
    } else {
        "iPhoneOS"
    };
    root.insert(
        "CFBundleSupportedPlatforms".to_owned(),
        Value::Array(vec![Value::String(platform.to_owned())]),
    );
    let families = device_families(settings);
    let families = families.into_iter().map(|id| Value::Integer(id.into()));
    insert_absent(
        &mut root,
        "UIDeviceFamily",
        Value::Array(families.collect()),
    );
    let xml = encode_xml_plist(&Value::Dictionary(root))?;
    stamp_ios_sdk_info_plist(&xml, sdk_version, target.is_simulator())
}

/// Returns the device families of `TARGETED_DEVICE_FAMILY`, iPhone by default.
pub(crate) fn device_families(settings: &BuildSettings) -> Vec<i64> {
    let raw = settings.get("TARGETED_DEVICE_FAMILY").unwrap_or_default();
    let families: Vec<i64> = raw
        .split(',')
        .filter_map(|part| part.trim().parse().ok())
        .collect();
    if families.is_empty() {
        vec![1]
    } else {
        families
    }
}

fn insert_absent(root: &mut Dictionary, key: &str, value: Value) {
    if !root.contains_key(key) {
        root.insert(key.to_owned(), value);
    }
}

/// Adds the keys that `GENERATE_INFOPLIST_FILE` takes from `INFOPLIST_KEY_*` settings.
fn insert_generated_keys(root: &mut Dictionary, settings: &BuildSettings) {
    for name in settings.0.keys() {
        let Some(key) = name.strip_prefix(INFOPLIST_KEY_PREFIX) else {
            continue;
        };
        // Other keys, such as `UISupportedInterfaceOrientations_iPad`, need more than a copy.
        if !key.starts_with("CF") && !key.starts_with("NS") {
            continue;
        }
        let value = match settings.get(name).as_deref() {
            None => continue,
            Some("YES") => Value::Boolean(true),
            Some("NO") => Value::Boolean(false),
            Some(text) => Value::String(text.to_owned()),
        };
        insert_absent(root, key, value);
    }
}

/// Expands an entitlements file, or returns `None` when it grants nothing.
///
/// A simulator app has no provisioning profile, so its identifier and keychain access are added.
///
/// # Errors
///
/// Returns [`XdevError`] when the file is not a property list with a dictionary.
pub(crate) fn render_entitlements(
    raw: &[u8],
    source: &Path,
    settings: &BuildSettings,
    bundle_id: &str,
    target: LinuxBuildTarget,
) -> Result<Option<Vec<u8>>, XdevError> {
    let context = source.display().to_string();
    let mut root = parse_dictionary(raw, &context)?;
    if root.is_empty() {
        return Ok(None);
    }
    let mut settings = settings.clone();
    if target.is_simulator() {
        for name in SIGNING_SETTINGS {
            settings.set(name, SIMULATOR_IDENTIFIER_PREFIX);
        }
    }
    expand_dictionary(&mut root, &settings, &context)?;
    if target.is_simulator() {
        let application = Value::String(format!("{SIMULATOR_IDENTIFIER_PREFIX}{bundle_id}"));
        let mut groups = match root.remove("keychain-access-groups") {
            Some(Value::Array(groups)) => groups,
            _ => Vec::new(),
        };
        if !groups.contains(&application) {
            groups.push(application.clone());
        }
        root.insert("keychain-access-groups".to_owned(), Value::Array(groups));
        root.insert("application-identifier".to_owned(), application);
        root.insert("get-task-allow".to_owned(), Value::Boolean(true));
    }
    encode_xml_plist(&Value::Dictionary(root)).map(Some)
}

fn parse_dictionary(raw: &[u8], context: &str) -> Result<Dictionary, XdevError> {
    if raw.len() > INFO_PLIST_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("{context} exceeds {INFO_PLIST_BYTES_MAX} bytes"),
        ));
    }
    let invalid = |detail: String| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed parsing {context}: {detail}"),
        )
    };
    Value::from_reader(Cursor::new(raw))
        .map_err(|err| invalid(err.to_string()))?
        .into_dictionary()
        .ok_or_else(|| invalid("the root is not a dictionary".to_owned()))
}

fn expand_dictionary(
    root: &mut Dictionary,
    settings: &BuildSettings,
    context: &str,
) -> Result<(), XdevError> {
    let mut stack: Vec<&mut Value> = root.iter_mut().map(|(_, value)| value).collect();
    let mut visited = 0usize;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > PLIST_NODES_MAX {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("{context} exceeds {PLIST_NODES_MAX} values"),
            ));
        }
        match node {
            Value::String(text) => *text = settings.expand(text),
            Value::Array(items) => stack.extend(items),
            Value::Dictionary(items) => stack.extend(items.iter_mut().map(|(_, value)| value)),
            _ => {}
        }
    }
    Ok(())
}

/// Names the build setting an expanded plist still refers to, which would reach the app verbatim.
fn reject_unresolved(root: &Dictionary, context: &str) -> Result<(), XdevError> {
    let mut stack: Vec<&Value> = root.values().collect();
    while let Some(node) = stack.pop() {
        match node {
            Value::String(text) => {
                let mut rest = text.as_str();
                while let Some((_, _, after)) = split_reference(rest) {
                    let name = after.split([')', '}', ':']).next().unwrap_or(after);
                    if !SIGNING_SETTINGS.contains(&name) {
                        return Err(XdevError::new(
                            ErrorCode::InvalidManifest,
                            format!("{context} uses the unknown build setting `{name}`"),
                        ));
                    }
                    rest = after;
                }
            }
            Value::Array(items) => stack.extend(items),
            Value::Dictionary(items) => stack.extend(items.values()),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(pairs: &[(&str, &str)]) -> BuildSettings {
        BuildSettings::new(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        )
    }

    fn dictionary(bytes: &[u8]) -> Dictionary {
        parse_dictionary(bytes, "test").unwrap()
    }

    fn plist(body: &str) -> Vec<u8> {
        format!("<plist version=\"1.0\"><dict>{body}</dict></plist>").into_bytes()
    }

    const IDENTITY: ExtensionIdentity<'static> = ExtensionIdentity {
        target_name: "Share-Demo",
        product: "Share_Demo",
        bundle_id: "dev.demo.app.share",
        deployment_target: "17.0",
    };

    fn render(raw: Option<&[u8]>, settings: &BuildSettings) -> Result<Dictionary, XdevError> {
        render_extension_info_plist(
            raw,
            settings,
            IDENTITY,
            LinuxBuildTarget::DeviceArm64,
            "26.0",
        )
        .map(|bytes| dictionary(&bytes))
    }

    #[test]
    fn expands_nested_settings_and_modifiers() {
        let settings = settings(&[
            ("TARGET_NAME", "Share Demo"),
            ("PRODUCT_NAME", "$(TARGET_NAME)"),
            ("SUFFIX", "NAME"),
            ("LOOP", "$(LOOP)x"),
        ]);
        for (text, expected) in [
            ("dev.${PRODUCT_NAME}", "dev.Share Demo"),
            ("$(PRODUCT_NAME:rfc1034identifier)", "Share-Demo"),
            ("$(PRODUCT_NAME:c99extidentifier)", "Share_Demo"),
            ("$(TARGET_NAME:upper)", "SHARE DEMO"),
            ("$(TARGET_$(SUFFIX))", "Share Demo"),
            ("$(UNKNOWN) $5 $(open", "$(UNKNOWN) $5 $(open"),
            ("$(TARGET_NAME:base)", "$(TARGET_NAME:base)"),
        ] {
            assert_eq!(settings.expand(text), expected, "{text}");
        }
        assert!(settings.expand("$(LOOP)").len() < 64);
        assert_eq!(c99_identifier("2-Widgets"), "_2_Widgets");
    }

    #[test]
    fn info_plist_keeps_custom_keys_and_adds_generated_ones() {
        let settings = settings(&[
            ("MARKETING_VERSION", "2.3"),
            ("CURRENT_PROJECT_VERSION", "45"),
            ("INFOPLIST_KEY_CFBundleDisplayName", "My Widgets"),
            ("INFOPLIST_KEY_NSSupportsLiveActivities", "YES"),
            ("INFOPLIST_KEY_UILaunchScreen_Generation", "YES"),
            ("TARGETED_DEVICE_FAMILY", "1,2"),
            ("GROUP", "group.dev.demo"),
        ]);
        let raw = plist(
            "<key>NSExtension</key><dict><key>NSExtensionPointIdentifier</key>\
             <string>com.apple.widgetkit-extension</string></dict>\
             <key>CFBundleIdentifier</key><string>stale</string>\
             <key>ExpoWidgetsAppGroupIdentifier</key><string>$(GROUP)</string>\
             <key>CFBundleVersion</key><string>7</string>",
        );
        let root = render(Some(&raw), &settings).unwrap();
        let text = |key: &str| root.get(key).and_then(Value::as_string);
        for (key, expected) in [
            ("CFBundleIdentifier", "dev.demo.app.share"),
            ("CFBundleExecutable", "Share_Demo"),
            ("CFBundleName", "Share_Demo"),
            ("CFBundleDisplayName", "My Widgets"),
            ("CFBundlePackageType", "XPC!"),
            ("CFBundleShortVersionString", "2.3"),
            ("CFBundleVersion", "7"),
            ("MinimumOSVersion", "17.0"),
            ("ExpoWidgetsAppGroupIdentifier", "group.dev.demo"),
            ("DTSDKName", "iphoneos26.0"),
        ] {
            assert_eq!(text(key), Some(expected), "{key}");
        }
        assert_eq!(
            root.get("NSSupportsLiveActivities"),
            Some(&Value::Boolean(true))
        );
        assert!(!root.contains_key("UILaunchScreen_Generation"));
        let extension = root.get("NSExtension").unwrap().as_dictionary().unwrap();
        assert_eq!(
            extension.get("NSExtensionPointIdentifier"),
            Some(&Value::String("com.apple.widgetkit-extension".to_owned()))
        );
        let families = root.get("UIDeviceFamily").unwrap().as_array().unwrap();
        assert_eq!(families.len(), 2);
    }

    #[test]
    fn info_plist_errors_name_the_problem() {
        let unknown = plist("<key>NSExtension</key><dict/><key>A</key><string>$(NOPE)</string>");
        let err = render(Some(&unknown), &settings(&[])).unwrap_err();
        assert!(err.message().contains("`NOPE`"), "{err}");
        let err = render(None, &settings(&[])).unwrap_err();
        assert!(err.message().contains("NSExtension"), "{err}");
        assert!(render(Some(b"nonsense"), &settings(&[])).is_err());

        let signing = plist(
            "<key>NSExtension</key><dict/><key>A</key><string>$(AppIdentifierPrefix)x</string>",
        );
        render(Some(&signing), &settings(&[])).unwrap();
    }

    #[test]
    fn entitlements_keep_signing_settings_for_devices_and_complete_simulators() {
        let raw = plist(
            "<key>com.apple.security.application-groups</key><array>\
             <string>group.$(PRODUCT_BUNDLE_IDENTIFIER)</string></array>\
             <key>keychain-access-groups</key><array>\
             <string>$(AppIdentifierPrefix)shared</string></array>",
        );
        let settings = settings(&[("PRODUCT_BUNDLE_IDENTIFIER", "dev.demo.app")]);
        let render = |raw: &[u8], target| {
            render_entitlements(raw, Path::new("e"), &settings, "dev.demo.app", target).unwrap()
        };
        let list = |root: &Dictionary, key: &str| -> Vec<String> {
            let items = root.get(key).unwrap().as_array().unwrap();
            items
                .iter()
                .map(|item| item.as_string().unwrap().to_owned())
                .collect()
        };

        let device = dictionary(&render(&raw, LinuxBuildTarget::DeviceArm64).unwrap());
        assert_eq!(
            list(&device, "com.apple.security.application-groups"),
            ["group.dev.demo.app"]
        );
        assert_eq!(
            list(&device, "keychain-access-groups"),
            ["$(AppIdentifierPrefix)shared"]
        );
        assert!(!device.contains_key("get-task-allow"));

        let simulator = dictionary(&render(&raw, LinuxBuildTarget::SimulatorX86_64).unwrap());
        assert_eq!(
            list(&simulator, "keychain-access-groups"),
            ["0000000000.shared", "0000000000.dev.demo.app"]
        );
        assert_eq!(
            simulator.get("application-identifier"),
            Some(&Value::String("0000000000.dev.demo.app".to_owned()))
        );
        assert_eq!(
            list(&simulator, "com.apple.security.application-groups"),
            ["group.dev.demo.app"]
        );

        assert_eq!(render(&plist(""), LinuxBuildTarget::DeviceArm64), None);
    }
}
