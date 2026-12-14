//! Pure-Rust `OpenStep` `.pbxproj` reader extracting iOS app target metadata.
//!
//! Parses Xcode's `project.pbxproj` ASCII plist format using bounded, non-recursive scans so
//! `xdev` reads bundle IDs, `Info.plist` paths, deployment targets, Swift versions, device
//! families, and entitlements without requiring `xcodebuild` or Ruby `xcodeproj`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::error::{ErrorCode, XdevError};

/// Maximum `.pbxproj` file size accepted (16 MiB).
pub const PBXPROJ_BYTES_MAX: u64 = 16 * 1024 * 1024;

/// Maximum top-level object records scanned inside `objects = { ... }`.
const PBX_OBJECTS_MAX: usize = 65_536;

/// Maximum scalar build settings captured per `XCBuildConfiguration`.
const PBX_SETTINGS_MAX: usize = 512;

/// Extracted build settings for a single Xcode build configuration (for example `Debug`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PbxBuildConfig {
    /// Configuration name (for example `Debug` or `Release`).
    pub name: String,
    /// `PRODUCT_BUNDLE_IDENTIFIER` when declared.
    pub bundle_identifier: Option<String>,
    /// `INFOPLIST_FILE` relative path when declared.
    pub info_plist_file: Option<String>,
    /// `IPHONEOS_DEPLOYMENT_TARGET` (for example `16.4`).
    pub deployment_target: Option<String>,
    /// `SWIFT_VERSION` (for example `5.0`).
    pub swift_version: Option<String>,
    /// `TARGETED_DEVICE_FAMILY` raw string (for example `1` or `1,2`).
    pub targeted_device_family: Option<String>,
    /// `CODE_SIGN_ENTITLEMENTS` relative path when declared.
    pub entitlements_file: Option<String>,
    /// `PRODUCT_NAME` override when declared.
    pub product_name: Option<String>,
    /// `SDKROOT` override when declared (for example `iphoneos` or `watchos`).
    pub sdkroot: Option<String>,
    /// All scalar build settings declared inside `buildSettings = { ... }`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub build_settings: BTreeMap<String, String>,
}

/// Extracted iOS application target from `project.pbxproj`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PbxAppTarget {
    /// Xcode native target name (for example `MedMate` or `NitroUI Example`).
    pub name: String,
    /// Xcode product name when specified.
    pub product_name: Option<String>,
    /// Per-configuration build settings (`Debug`, `Release`, etc.).
    pub configurations: BTreeMap<String, PbxBuildConfig>,
}

impl PbxAppTarget {
    /// Selects the requested configuration, retaining support for single custom configurations.
    #[must_use]
    pub fn settings(
        &self,
        configuration: crate::model::BuildConfiguration,
    ) -> Option<&PbxBuildConfig> {
        let name = match configuration {
            crate::model::BuildConfiguration::Debug => "Debug",
            crate::model::BuildConfiguration::Release => "Release",
        };
        self.configurations
            .get(name)
            .or_else(|| self.configurations.values().next())
    }
}

/// Parsed summary of an Xcode `.xcodeproj/project.pbxproj`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PbxProjectMetadata {
    /// Application targets (`productType = "com.apple.product-type.application"`).
    pub app_targets: Vec<PbxAppTarget>,
    /// Project-level default deployment target if set on the `PBXProject` config list.
    pub project_deployment_target: Option<String>,
    /// Project-level build configurations (`Debug`, `Release`, etc.).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_configurations: BTreeMap<String, PbxBuildConfig>,
}

impl PbxProjectMetadata {
    /// Merges project-level and target-level scalar build settings for `configuration`
    /// (target settings override project settings).
    #[must_use]
    pub fn merged_build_settings(
        &self,
        target: &PbxAppTarget,
        configuration: crate::model::BuildConfiguration,
    ) -> BTreeMap<String, String> {
        let mut merged = BTreeMap::new();
        let name = match configuration {
            crate::model::BuildConfiguration::Debug => "Debug",
            crate::model::BuildConfiguration::Release => "Release",
        };
        if let Some(proj_cfg) = self
            .project_configurations
            .get(name)
            .or_else(|| self.project_configurations.values().next())
        {
            merged.extend(
                proj_cfg
                    .build_settings
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }
        if let Some(target_cfg) = target.settings(configuration) {
            merged.extend(
                target_cfg
                    .build_settings
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }
        merged
    }

    /// Selects the primary `iOS` application target, ignoring non-`iOS` companion targets
    /// (such as `watchOS`, `tvOS`, `visionOS`, or `macOS`) unless `requested_scheme` matches them.
    #[must_use]
    pub fn primary_ios_app_target(&self, requested_scheme: Option<&str>) -> Option<&PbxAppTarget> {
        if let Some(req) = requested_scheme {
            return self.app_targets.iter().find(|t| t.name == req);
        }
        self.app_targets
            .iter()
            .find(|t| !is_non_ios_app_target(t))
            .or_else(|| self.app_targets.first())
    }
}

fn is_non_ios_app_target(target: &PbxAppTarget) -> bool {
    if target.configurations.is_empty() {
        return false;
    }
    let has_explicit_ios_sdk = target.configurations.values().any(|cfg| {
        cfg.sdkroot
            .as_deref()
            .is_some_and(|sdk| sdk.starts_with("iphone"))
    });
    if has_explicit_ios_sdk {
        return false;
    }
    target.configurations.values().any(|cfg| {
        cfg.sdkroot.as_deref().is_some_and(|sdk| {
            matches!(
                sdk,
                "watchos"
                    | "watchsimulator"
                    | "appletvos"
                    | "appletvsimulator"
                    | "xros"
                    | "xrsimulator"
                    | "macosx"
            )
        })
    })
}

/// Reads and parses a `.pbxproj` file with a strict [`PBXPROJ_BYTES_MAX`] bound.
///
/// # Errors
///
/// Returns [`XdevError`] when the file cannot be opened, exceeds [`PBXPROJ_BYTES_MAX`],
/// is not valid UTF-8, or contains no recognizable `objects` table.
pub fn read_pbxproj(path: &Path) -> Result<PbxProjectMetadata, XdevError> {
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let meta = file.metadata().map_err(|err| XdevError::io(path, &err))?;
    if meta.len() > PBXPROJ_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "project.pbxproj exceeds {PBXPROJ_BYTES_MAX} bytes ({} bytes): {}",
                meta.len(),
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(PBXPROJ_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| XdevError::io(path, &err))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > PBXPROJ_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("project.pbxproj exceeded {PBXPROJ_BYTES_MAX} bytes while reading"),
        ));
    }
    let text = String::from_utf8(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "project.pbxproj is not valid UTF-8 ({}): {err}",
                path.display()
            ),
        )
    })?;
    parse_pbxproj(&text)
}

/// Parses `OpenStep` `.pbxproj` text into [`PbxProjectMetadata`].
///
/// # Errors
///
/// Returns [`XdevError`] when the input lacks a valid `objects = { ... };` section.
pub fn parse_pbxproj(input: &str) -> Result<PbxProjectMetadata, XdevError> {
    let objects_slice = extract_named_brace_block(input, "objects").ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            "project.pbxproj is missing an `objects = { ... }` block",
        )
    })?;

    let records = split_object_records(objects_slice);
    let mut config_lists: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut build_configs: BTreeMap<String, PbxBuildConfig> = BTreeMap::new();
    let mut raw_targets: Vec<(String, Option<String>, String)> = Vec::new();
    let mut project_config_list_id: Option<String> = None;

    for (id, body) in &records {
        let Some(isa) = extract_scalar_field(body, "isa") else {
            continue;
        };
        match isa.as_str() {
            "XCBuildConfiguration" => {
                if let Some(cfg) = parse_build_config(body) {
                    build_configs.insert(id.clone(), cfg);
                }
            }
            "XCConfigurationList" => {
                let ids = extract_id_list(body, "buildConfigurations");
                config_lists.insert(id.clone(), ids);
            }
            "PBXNativeTarget" => {
                let prod_type = extract_scalar_field(body, "productType");
                if prod_type.as_deref() == Some("com.apple.product-type.application")
                    && let Some(name) = extract_scalar_field(body, "name")
                    && let Some(list_id) = extract_scalar_field(body, "buildConfigurationList")
                {
                    let prod_name = extract_scalar_field(body, "productName");
                    raw_targets.push((name, prod_name, list_id));
                }
            }
            "PBXProject" => {
                project_config_list_id = extract_scalar_field(body, "buildConfigurationList");
            }
            _ => {}
        }
    }

    let project_deployment_target = project_config_list_id
        .as_deref()
        .and_then(|list_id| config_lists.get(list_id))
        .and_then(|ids| {
            ids.iter()
                .filter_map(|cid| build_configs.get(cid))
                .find_map(|cfg| cfg.deployment_target.clone())
        });
    let project_configurations = project_config_list_id
        .as_deref()
        .map_or_else(BTreeMap::new, |list_id| {
            collect_configs_for_list(list_id, &config_lists, &build_configs)
        });

    let mut app_targets = Vec::new();
    for (name, product_name, list_id) in raw_targets {
        let configurations = collect_configs_for_list(&list_id, &config_lists, &build_configs);
        app_targets.push(PbxAppTarget {
            name,
            product_name,
            configurations,
        });
    }

    Ok(PbxProjectMetadata {
        app_targets,
        project_deployment_target,
        project_configurations,
    })
}

fn collect_configs_for_list(
    list_id: &str,
    config_lists: &BTreeMap<String, Vec<String>>,
    build_configs: &BTreeMap<String, PbxBuildConfig>,
) -> BTreeMap<String, PbxBuildConfig> {
    let mut out = BTreeMap::new();
    if let Some(cfg_ids) = config_lists.get(list_id) {
        for cid in cfg_ids {
            if let Some(cfg) = build_configs.get(cid) {
                out.insert(cfg.name.clone(), cfg.clone());
            }
        }
    }
    out
}

fn parse_build_config(body: &str) -> Option<PbxBuildConfig> {
    let name = extract_scalar_field(body, "name")?;
    let settings = extract_named_brace_block(body, "buildSettings").unwrap_or("");
    Some(PbxBuildConfig {
        name,
        bundle_identifier: extract_scalar_field(settings, "PRODUCT_BUNDLE_IDENTIFIER"),
        info_plist_file: extract_scalar_field(settings, "INFOPLIST_FILE"),
        deployment_target: extract_scalar_field(settings, "IPHONEOS_DEPLOYMENT_TARGET"),
        swift_version: extract_scalar_field(settings, "SWIFT_VERSION"),
        targeted_device_family: extract_scalar_field(settings, "TARGETED_DEVICE_FAMILY"),
        entitlements_file: extract_scalar_field(settings, "CODE_SIGN_ENTITLEMENTS"),
        product_name: extract_scalar_field(settings, "PRODUCT_NAME"),
        sdkroot: extract_scalar_field(settings, "SDKROOT"),
        build_settings: extract_all_scalar_fields(settings),
    })
}

fn extract_all_scalar_fields(text: &str) -> BTreeMap<String, String> {
    let bytes = text.as_bytes();
    let mut out = BTreeMap::new();
    let mut idx: usize = 0;
    while idx < bytes.len() && out.len() < PBX_SETTINGS_MAX {
        idx = skip_ws_and_comments(bytes, idx);
        if idx >= bytes.len() {
            break;
        }
        if let Some((token, after_tok)) = read_atom(text, idx) {
            let eq = skip_ws_and_comments(bytes, after_tok);
            if bytes.get(eq).copied() == Some(b'=') {
                let val_start = skip_ws_and_comments(bytes, eq + 1);
                if let Some((val, _)) = read_atom(text, val_start) {
                    out.insert(token, val);
                }
            }
            idx = advance_past_statement(bytes, eq);
        } else {
            idx += 1;
        }
    }
    out
}

fn split_object_records(block: &str) -> Vec<(String, String)> {
    let bytes = block.as_bytes();
    let mut results = Vec::new();
    let mut idx: usize = 0;

    while idx < bytes.len() && results.len() < PBX_OBJECTS_MAX {
        idx = skip_ws_and_comments(bytes, idx);
        if idx >= bytes.len() {
            break;
        }
        let parsed_id = read_atom(block, idx);
        let Some((id, after_id)) = parsed_id else {
            idx += 1;
            continue;
        };
        let after_eq = skip_ws_and_comments(bytes, after_id);
        if bytes.get(after_eq).copied() != Some(b'=') {
            idx = after_eq.saturating_add(1);
            continue;
        }
        let brace_start = skip_ws_and_comments(bytes, after_eq + 1);
        if bytes.get(brace_start).copied() != Some(b'{') {
            idx = brace_start.saturating_add(1);
            continue;
        }
        let Some(brace_end) = find_matching_delim(bytes, brace_start, b'{', b'}') else {
            break;
        };
        if let Some(body) = block.get(brace_start + 1..brace_end) {
            results.push((id, body.to_owned()));
        }
        idx = brace_end + 1;
        if bytes.get(idx).copied() == Some(b';') {
            idx += 1;
        }
    }

    results
}

fn extract_named_brace_block<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let bytes = text.as_bytes();
    let mut idx: usize = 0;
    while idx < bytes.len() {
        idx = skip_ws_and_comments(bytes, idx);
        if idx >= bytes.len() {
            break;
        }
        if let Some((token, after_tok)) = read_atom(text, idx) {
            let eq = skip_ws_and_comments(bytes, after_tok);
            if token == key && bytes.get(eq).copied() == Some(b'=') {
                let open = skip_ws_and_comments(bytes, eq + 1);
                if bytes.get(open).copied() == Some(b'{') {
                    let close = find_matching_delim(bytes, open, b'{', b'}')?;
                    return text.get(open + 1..close);
                }
            }
            idx = advance_past_statement(bytes, eq);
        } else {
            idx += 1;
        }
    }
    None
}

fn extract_scalar_field(text: &str, key: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut idx: usize = 0;
    while idx < bytes.len() {
        idx = skip_ws_and_comments(bytes, idx);
        if idx >= bytes.len() {
            break;
        }
        if let Some((token, after_tok)) = read_atom(text, idx) {
            let eq = skip_ws_and_comments(bytes, after_tok);
            if token == key && bytes.get(eq).copied() == Some(b'=') {
                let val_start = skip_ws_and_comments(bytes, eq + 1);
                if let Some((val, _)) = read_atom(text, val_start) {
                    return Some(val);
                }
            }
            idx = advance_past_statement(bytes, eq);
        } else {
            idx += 1;
        }
    }
    None
}

fn extract_id_list(text: &str, key: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut idx: usize = 0;
    while idx < bytes.len() {
        idx = skip_ws_and_comments(bytes, idx);
        if idx >= bytes.len() {
            break;
        }
        if let Some((token, after_tok)) = read_atom(text, idx) {
            let eq = skip_ws_and_comments(bytes, after_tok);
            if token == key && bytes.get(eq).copied() == Some(b'=') {
                let open = skip_ws_and_comments(bytes, eq + 1);
                if bytes.get(open).copied() == Some(b'(')
                    && let Some(close) = find_matching_delim(bytes, open, b'(', b')')
                    && let Some(inner) = text.get(open + 1..close)
                {
                    return parse_id_items(inner);
                }
            }
            idx = advance_past_statement(bytes, eq);
        } else {
            idx += 1;
        }
    }
    Vec::new()
}

fn parse_id_items(inner: &str) -> Vec<String> {
    let bytes = inner.as_bytes();
    let mut out = Vec::new();
    let mut idx: usize = 0;
    while idx < bytes.len() {
        idx = skip_ws_and_comments(bytes, idx);
        if idx >= bytes.len() {
            break;
        }
        if let Some((atom, next)) = read_atom(inner, idx) {
            out.push(atom);
            idx = skip_ws_and_comments(bytes, next);
            if bytes.get(idx).copied() == Some(b',') {
                idx += 1;
            }
        } else {
            idx += 1;
        }
    }
    out
}

fn advance_past_statement(bytes: &[u8], start: usize) -> usize {
    let mut idx = start;
    if bytes.get(idx).copied() == Some(b'=') {
        idx = skip_ws_and_comments(bytes, idx + 1);
        match bytes.get(idx).copied() {
            Some(b'{') => {
                if let Some(end) = find_matching_delim(bytes, idx, b'{', b'}') {
                    idx = end + 1;
                }
            }
            Some(b'(') => {
                if let Some(end) = find_matching_delim(bytes, idx, b'(', b')') {
                    idx = end + 1;
                }
            }
            Some(b'"') => {
                idx = skip_quoted(bytes, idx);
            }
            _ => {}
        }
    }
    while idx < bytes.len() {
        let b = bytes.get(idx).copied();
        if b == Some(b';') {
            return idx + 1;
        }
        if b == Some(b'"') {
            idx = skip_quoted(bytes, idx);
            continue;
        }
        if b == Some(b'/') {
            let skipped = skip_ws_and_comments(bytes, idx);
            if skipped > idx {
                idx = skipped;
                continue;
            }
        }
        idx += 1;
    }
    idx
}

fn skip_ws_and_comments(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() {
        let Some(b) = bytes.get(idx).copied() else {
            break;
        };
        if b.is_ascii_whitespace() {
            idx += 1;
        } else if b == b'/' && bytes.get(idx + 1).copied() == Some(b'*') {
            idx += 2;
            while idx + 1 < bytes.len() {
                if bytes.get(idx).copied() == Some(b'*')
                    && bytes.get(idx + 1).copied() == Some(b'/')
                {
                    idx += 2;
                    break;
                }
                idx += 1;
            }
        } else if b == b'/' && bytes.get(idx + 1).copied() == Some(b'/') {
            idx += 2;
            while idx < bytes.len() && bytes.get(idx).copied() != Some(b'\n') {
                idx += 1;
            }
        } else {
            break;
        }
    }
    idx
}

fn skip_quoted(bytes: &[u8], start: usize) -> usize {
    let mut idx = start + 1;
    while idx < bytes.len() {
        match bytes.get(idx).copied() {
            Some(b'\\') => idx = idx.saturating_add(2),
            Some(b'"') => return idx + 1,
            _ => idx += 1,
        }
    }
    idx
}

fn read_atom(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let first = bytes.get(start).copied()?;
    if first == b'"' {
        let mut out = String::new();
        let mut idx = start + 1;
        while idx < bytes.len() {
            let b = bytes.get(idx).copied()?;
            if b == b'\\' {
                let next = bytes.get(idx + 1).copied()?;
                match next {
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    other => out.push(char::from(other)),
                }
                idx += 2;
            } else if b == b'"' {
                return Some((out, idx + 1));
            } else {
                let ch = text.get(idx..)?.chars().next()?;
                out.push(ch);
                idx += ch.len_utf8();
            }
        }
        return None;
    }

    let mut end = start;
    while let Some(b) = bytes.get(end).copied() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/' | b'$' | b'+') {
            end += 1;
        } else {
            break;
        }
    }
    if end == start {
        return None;
    }
    Some((text.get(start..end)?.to_owned(), end))
}

fn find_matching_delim(bytes: &[u8], open_idx: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth: u32 = 0;
    let mut idx = open_idx;
    while idx < bytes.len() {
        let b = bytes.get(idx).copied()?;
        if b == b'"' {
            idx = skip_quoted(bytes, idx);
            continue;
        }
        if b == b'/' {
            let skipped = skip_ws_and_comments(bytes, idx);
            if skipped > idx {
                idx = skipped;
                continue;
            }
        }
        if b == open {
            depth = depth.checked_add(1)?;
        } else if b == close {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(idx);
            }
        }
        idx += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PBXPROJ: &str = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objectVersion = 54;
	objects = {
		13B07F861A680F5B00A75B9A /* MedMate */ = {
			isa = PBXNativeTarget;
			buildConfigurationList = 13B07F931A680F5B00A75B9A /* Build configuration list */;
			name = MedMate;
			productName = MedMate;
			productType = "com.apple.product-type.application";
		};
		13B07F931A680F5B00A75B9A /* Build configuration list */ = {
			isa = XCConfigurationList;
			buildConfigurations = (
				13B07F941A680F5B00A75B9A /* Debug */,
				13B07F951A680F5B00A75B9A /* Release */,
			);
		};
		13B07F941A680F5B00A75B9A /* Debug */ = {
			isa = XCBuildConfiguration;
			buildSettings = {
				CODE_SIGN_ENTITLEMENTS = MedMate/MedMate.entitlements;
				INFOPLIST_FILE = MedMate/Info.plist;
				IPHONEOS_DEPLOYMENT_TARGET = 16.4;
				PRODUCT_BUNDLE_IDENTIFIER = "dev.medmate.app";
				PRODUCT_NAME = "$(TARGET_NAME)";
				SWIFT_VERSION = 5.0;
				TARGETED_DEVICE_FAMILY = "1";
			};
			name = Debug;
		};
		13B07F951A680F5B00A75B9A /* Release */ = {
			isa = XCBuildConfiguration;
			buildSettings = {
				INFOPLIST_FILE = MedMate/Info.plist;
				IPHONEOS_DEPLOYMENT_TARGET = 16.4;
				PRODUCT_BUNDLE_IDENTIFIER = "dev.medmate.app";
				SWIFT_VERSION = 5.0;
				TARGETED_DEVICE_FAMILY = "1,2";
			};
			name = Release;
		};
		83CBB9F71A601CBA00E9B192 /* Project object */ = {
			isa = PBXProject;
			buildConfigurationList = 83CBB9FA1A601CBA00E9B192;
		};
		83CBB9FA1A601CBA00E9B192 = {
			isa = XCConfigurationList;
			buildConfigurations = (
				13B07F941A680F5B00A75B9A,
			);
		};
	};
}
"#;

    #[test]
    fn extracts_app_target_and_configurations() {
        let meta = parse_pbxproj(SAMPLE_PBXPROJ).unwrap();
        assert_eq!(meta.project_deployment_target.as_deref(), Some("16.4"));
        assert_eq!(meta.app_targets.len(), 1);
        let app = &meta.app_targets[0];
        assert_eq!(app.name, "MedMate");
        let debug = app.configurations.get("Debug").unwrap();
        assert_eq!(debug.bundle_identifier.as_deref(), Some("dev.medmate.app"));
        assert_eq!(debug.info_plist_file.as_deref(), Some("MedMate/Info.plist"));
        assert_eq!(debug.swift_version.as_deref(), Some("5.0"));
        assert_eq!(debug.targeted_device_family.as_deref(), Some("1"));
        assert_eq!(
            debug.entitlements_file.as_deref(),
            Some("MedMate/MedMate.entitlements")
        );
        let release = app.configurations.get("Release").unwrap();
        assert_eq!(release.targeted_device_family.as_deref(), Some("1,2"));
    }

    #[test]
    fn rejects_pbxproj_without_objects_block() {
        let err = parse_pbxproj("{ archiveVersion = 1; }").unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);
    }

    #[test]
    fn prefers_ios_app_target_over_watchos_companion_target() {
        let raw = r#"// !$*UTF8*$!
{
  objects = {
    WATCH = {
      isa = PBXNativeTarget;
      buildConfigurationList = WLIST;
      name = DemoWatch;
      productType = "com.apple.product-type.application";
    };
    IOS = {
      isa = PBXNativeTarget;
      buildConfigurationList = ILIST;
      name = DemoApp;
      productType = "com.apple.product-type.application";
    };
    WLIST = { isa = XCConfigurationList; buildConfigurations = (WDBG); };
    ILIST = { isa = XCConfigurationList; buildConfigurations = (IDBG); };
    WDBG = {
      isa = XCBuildConfiguration;
      buildSettings = {
        IPHONEOS_DEPLOYMENT_TARGET = 16.4;
        PRODUCT_BUNDLE_IDENTIFIER = "dev.demo.watchkitapp";
        SDKROOT = watchos;
        WATCHOS_DEPLOYMENT_TARGET = 9.0;
      };
      name = Debug;
    };
    IDBG = {
      isa = XCBuildConfiguration;
      buildSettings = {
        IPHONEOS_DEPLOYMENT_TARGET = 16.4;
        PRODUCT_BUNDLE_IDENTIFIER = "dev.demo.ios";
      };
      name = Debug;
    };
  };
}
"#;
        let meta = parse_pbxproj(raw).unwrap();
        assert_eq!(meta.app_targets.len(), 2);
        let primary = meta.primary_ios_app_target(None).unwrap();
        assert_eq!(primary.name, "DemoApp");
        assert_eq!(
            primary.configurations["Debug"].bundle_identifier.as_deref(),
            Some("dev.demo.ios")
        );
        let explicit = meta.primary_ios_app_target(Some("DemoWatch")).unwrap();
        assert_eq!(explicit.name, "DemoWatch");
    }

    const SETTINGS_PBX: &str = r#"// !$*UTF8*$!
{
  objects = {
    APP = { isa = PBXNativeTarget; buildConfigurationList = ALIST; name = ReactNitro; productType = "com.apple.product-type.application"; };
    ALIST = { isa = XCConfigurationList; buildConfigurations = (ADBG, AREL); };
    PLIST = { isa = XCConfigurationList; buildConfigurations = (PDBG, PREL); };
    PROJ = { isa = PBXProject; buildConfigurationList = PLIST; };
    PDBG = { isa = XCBuildConfiguration; buildSettings = { SHARED_FLAG = from_project; APP_DISPLAY_NAME = "Project Fallback"; }; name = Debug; };
    PREL = { isa = XCBuildConfiguration; buildSettings = { SHARED_FLAG = release_project; }; name = Release; };
    ADBG = { isa = XCBuildConfiguration; buildSettings = { APP_DISPLAY_NAME = "T3Nitro Dev"; APP_URL_SCHEME = "t3nitro-dev"; LD_RUNPATH_SEARCH_PATHS = ("@executable_path/Frameworks"); }; name = Debug; };
    AREL = { isa = XCBuildConfiguration; buildSettings = { APP_DISPLAY_NAME = T3Nitro; APP_URL_SCHEME = t3nitro; }; name = Release; };
  };
}"#;

    #[test]
    fn captures_and_merges_custom_scalar_build_settings() {
        let meta = parse_pbxproj(SETTINGS_PBX).unwrap();
        let target = meta.primary_ios_app_target(Some("ReactNitro")).unwrap();

        let debug_merged =
            meta.merged_build_settings(target, crate::model::BuildConfiguration::Debug);
        assert_eq!(
            debug_merged.get("SHARED_FLAG").map(String::as_str),
            Some("from_project")
        );
        assert_eq!(
            debug_merged.get("APP_DISPLAY_NAME").map(String::as_str),
            Some("T3Nitro Dev")
        );
        assert_eq!(
            debug_merged.get("APP_URL_SCHEME").map(String::as_str),
            Some("t3nitro-dev")
        );
        assert!(!debug_merged.contains_key("LD_RUNPATH_SEARCH_PATHS"));

        let release_merged =
            meta.merged_build_settings(target, crate::model::BuildConfiguration::Release);
        assert_eq!(
            release_merged.get("SHARED_FLAG").map(String::as_str),
            Some("release_project")
        );
        assert_eq!(
            release_merged.get("APP_DISPLAY_NAME").map(String::as_str),
            Some("T3Nitro")
        );
        assert_eq!(
            release_merged.get("APP_URL_SCHEME").map(String::as_str),
            Some("t3nitro")
        );
    }
}
