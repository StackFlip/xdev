//! Compatibility helpers bridging host Swift compiler versions with older Darwin SDKs.
//!
//! Linux builds can pair a newer host Swift toolchain (for example `Swift 6.4.3`) with an
//! earlier Darwin SDK (for example `iOS 26.5` whose headers ship `Apple Swift 6.3.2`).
//! Third-party Swift packages frequently guard newer Apple SDK symbols using
//! `#if ... compiler(>=6.4)` without a matching SDK symbol check. This module probes the
//! active SDK's compiler version and safely rewrites incompatible `compiler(...)` guards inside
//! staged sources and resolved `SwiftPM` checkouts before `swift build` compiles them.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::overlay::SafeOutputRoot;

/// Marker file inside a `SwiftPM` scratch directory (`.build/`) recording checkout names modified
/// for Darwin SDK compatibility so dependency changes can cleanly refresh them.
pub const ADAPTED_CHECKOUTS_STAMP_FILE: &str = ".xdev-adapted-checkouts.txt";

const MAX_CHECKOUT_DEPTH: usize = 32;
const MAX_CHECKOUT_SWIFT_FILES: usize = 50_000;
const MAX_SWIFT_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SDK_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_SWIFTINTERFACE_HEADER_BYTES: usize = 4096;
const MAX_STAMP_FILE_BYTES: u64 = 64 * 1024;
const MAX_SWIFTMODULE_ENTRIES: usize = 64;
const SDK_COMPAT_CACHE_SCHEMA_VERSION: u32 = 1;
const SDK_COMPAT_CACHE_SUBDIR: &str = "sdk-compat";
const MAX_SDK_COMPAT_CACHE_BYTES: u64 = 16 * 1024;

/// Discovered `iOS` SDK version and underlying Swift compiler version for a Darwin SDK bundle.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SdkSwiftCompatInfo {
    /// Apple `iOS` SDK version string read from `SDKSettings.json` (for example `"26.5"`).
    pub sdk_version: String,
    /// Effective `(major, minor)` Swift compiler version shipped with the active SDK.
    pub sdk_swift_version: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SdkMetadataStamp {
    len: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CachedSdkCompatRecord {
    schema_version: u32,
    sdk_root: String,
    settings: SdkMetadataStamp,
    swift_sdk_manifest: Option<SdkMetadataStamp>,
    compat: SdkSwiftCompatInfo,
}

/// Parses a `major[.minor[.patch]]` numeric version string into `(major, minor)`.
#[must_use]
pub fn parse_major_minor(version: &str) -> Option<(u32, u32)> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('.');
    let major_raw = parts.next()?;
    if major_raw.is_empty() || !major_raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let major: u32 = major_raw.parse().ok()?;
    let minor: u32 = match parts.next() {
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            raw.parse().ok()?
        }
        None => 0,
    };
    Some((major, minor))
}

/// Infers the maximum Swift compiler `(major, minor)` bundled with an Apple `iOS` SDK version
/// when `.swiftinterface` metadata is unavailable.
#[must_use]
pub const fn infer_sdk_swift_ceiling_from_ios_version(
    ios_version: (u32, u32),
) -> Option<(u32, u32)> {
    match ios_version.0 {
        ..=16 => Some((5, 8)),
        17 => Some((5, 10)),
        18..=25 => Some((6, 1)),
        26 => Some((6, 3)),
        27.. => None,
    }
}

/// Extracts the `(major, minor)` Swift compiler version from the `// swift-compiler-version:`
/// header of an Apple `.swiftinterface` file.
#[must_use]
pub fn parse_swiftinterface_compiler_version(header: &str) -> Option<(u32, u32)> {
    for line in header.lines().take(16) {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("// swift-compiler-version:") {
            continue;
        }
        let Some((_, after_swift)) = trimmed.split_once("Swift version ") else {
            continue;
        };
        let ver_raw: String = after_swift
            .chars()
            .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
            .collect();
        if let Some(parsed) = parse_major_minor(&ver_raw) {
            return Some(parsed);
        }
    }
    None
}

#[derive(serde::Deserialize)]
struct SwiftSdkManifest {
    #[serde(rename = "targetTriples")]
    target_triples: BTreeMap<String, SwiftSdkTriple>,
}

#[derive(serde::Deserialize)]
struct SwiftSdkTriple {
    #[serde(rename = "sdkRootPath")]
    sdk_root_path: String,
}

#[derive(serde::Deserialize)]
struct SdkSettingsManifest {
    #[serde(rename = "Version")]
    version: String,
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > max_bytes {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if u64::try_from(bytes.len()).ok()? > max_bytes {
        return None;
    }
    Some(bytes)
}

fn push_unique_candidate(out: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !out.contains(&candidate) {
        out.push(candidate);
    }
}

pub(crate) fn collect_sdk_root_candidates(darwin_sdk_root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let sdk_json = darwin_sdk_root.join("swift-sdk.json");
    if let Some(bytes) = read_bounded_regular_file(&sdk_json, MAX_SDK_METADATA_BYTES)
        && let Ok(doc) = serde_json::from_slice::<SwiftSdkManifest>(&bytes)
    {
        for key in [
            "arm64-apple-ios",
            "x86_64-apple-ios-simulator",
            "arm64-apple-ios-simulator",
        ] {
            if let Some(triple) = doc.target_triples.get(key) {
                let rel = Path::new(&triple.sdk_root_path);
                if !rel.as_os_str().is_empty()
                    && !rel.is_absolute()
                    && !rel.components().any(|comp| comp == Component::ParentDir)
                {
                    push_unique_candidate(&mut candidates, darwin_sdk_root.join(rel));
                }
            }
        }
    }
    push_unique_candidate(
        &mut candidates,
        darwin_sdk_root.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk"),
    );
    push_unique_candidate(
        &mut candidates,
        darwin_sdk_root.join(
            "Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk",
        ),
    );
    candidates
}

fn read_sdk_version_from_settings(sdk_root: &Path) -> Option<String> {
    let settings_path = sdk_root.join("SDKSettings.json");
    let bytes = read_bounded_regular_file(&settings_path, MAX_SDK_METADATA_BYTES)?;
    let parsed: SdkSettingsManifest = serde_json::from_slice(&bytes).ok()?;
    let trimmed = parsed.version.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

fn probe_swiftinterface_version_in_sdk(sdk_root: &Path) -> Option<(u32, u32)> {
    let frameworks_dir = sdk_root.join("System/Library/Frameworks");
    for framework in ["UIKit", "Foundation", "SwiftUI"] {
        let swiftmodule_dir = frameworks_dir
            .join(format!("{framework}.framework"))
            .join("Modules")
            .join(format!("{framework}.swiftmodule"));
        let Ok(entries) = fs::read_dir(&swiftmodule_dir) else {
            continue;
        };
        let mut paths = Vec::new();
        for entry in entries.take(MAX_SWIFTMODULE_ENTRIES).flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("swiftinterface")
                && path.is_file()
            {
                paths.push(path);
            }
        }
        paths.sort();
        for iface_path in paths {
            let Ok(file) = File::open(&iface_path) else {
                continue;
            };
            let mut buf = Vec::new();
            if file
                .take(MAX_SWIFTINTERFACE_HEADER_BYTES as u64)
                .read_to_end(&mut buf)
                .is_err()
            {
                continue;
            }
            let header = String::from_utf8_lossy(&buf);
            if let Some(version) = parse_swiftinterface_compiler_version(&header) {
                return Some(version);
            }
        }
    }
    None
}

fn probe_sdk_root_compat(sdk_root: &Path) -> Option<SdkSwiftCompatInfo> {
    let sdk_version = read_sdk_version_from_settings(sdk_root)?;
    let swiftinterface_ver = probe_swiftinterface_version_in_sdk(sdk_root);
    let sdk_swift_version = swiftinterface_ver.or_else(|| {
        parse_major_minor(&sdk_version).and_then(infer_sdk_swift_ceiling_from_ios_version)
    });
    Some(SdkSwiftCompatInfo {
        sdk_version,
        sdk_swift_version,
    })
}

fn read_metadata_stamp(path: &Path) -> Option<SdkMetadataStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_SDK_METADATA_BYTES {
        return None;
    }
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(SdkMetadataStamp {
        len: meta.len(),
        mtime_secs: modified.as_secs(),
        mtime_nanos: modified.subsec_nanos(),
    })
}

const fn hex_digit(nibble: u8) -> char {
    match nibble & 0x0f {
        0 => '0',
        1 => '1',
        2 => '2',
        3 => '3',
        4 => '4',
        5 => '5',
        6 => '6',
        7 => '7',
        8 => '8',
        9 => '9',
        10 => 'a',
        11 => 'b',
        12 => 'c',
        13 => 'd',
        14 => 'e',
        _ => 'f',
    }
}

fn sdk_compat_cache_key(canonical_bundle: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"xdev-sdk-compat-v1\0");
    hasher.update(canonical_bundle.as_os_str().as_encoded_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for &byte in digest.iter().take(8) {
        hex.push(hex_digit(byte >> 4));
        hex.push(hex_digit(byte));
    }
    format!("{hex}.json")
}

fn find_first_sdk_root_with_stamp(darwin_sdk_root: &Path) -> Option<(PathBuf, SdkMetadataStamp)> {
    for sdk_root in collect_sdk_root_candidates(darwin_sdk_root) {
        if let Some(stamp) = read_metadata_stamp(&sdk_root.join("SDKSettings.json")) {
            let canonical_sdk = fs::canonicalize(&sdk_root).unwrap_or(sdk_root);
            return Some((canonical_sdk, stamp));
        }
    }
    None
}

fn load_cached_sdk_compat(
    cache_base: &Path,
    cache_file_name: &str,
    canonical_sdk: &Path,
    settings_stamp: &SdkMetadataStamp,
    swift_sdk_stamp: Option<&SdkMetadataStamp>,
) -> Option<SdkSwiftCompatInfo> {
    let base_root = SafeOutputRoot::open_or_create(cache_base).ok()?;
    let subdir_root = base_root
        .open_subdir(Path::new(SDK_COMPAT_CACHE_SUBDIR))
        .ok()?;
    let entry_path = subdir_root.path().join(cache_file_name);
    let bytes = read_bounded_regular_file(&entry_path, MAX_SDK_COMPAT_CACHE_BYTES)?;
    let record: CachedSdkCompatRecord = serde_json::from_slice(&bytes).ok()?;
    if record.schema_version != SDK_COMPAT_CACHE_SCHEMA_VERSION {
        return None;
    }
    if Path::new(&record.sdk_root) != canonical_sdk
        || &record.settings != settings_stamp
        || record.swift_sdk_manifest.as_ref() != swift_sdk_stamp
    {
        return None;
    }
    Some(record.compat)
}

fn store_cached_sdk_compat(
    cache_base: &Path,
    cache_file_name: &str,
    canonical_sdk: &Path,
    settings_stamp: &SdkMetadataStamp,
    swift_sdk_stamp: Option<&SdkMetadataStamp>,
    compat: &SdkSwiftCompatInfo,
) {
    let Ok(base_root) = SafeOutputRoot::open_or_create(cache_base) else {
        return;
    };
    let Ok(subdir_root) = base_root.open_subdir(Path::new(SDK_COMPAT_CACHE_SUBDIR)) else {
        return;
    };
    let record = CachedSdkCompatRecord {
        schema_version: SDK_COMPAT_CACHE_SCHEMA_VERSION,
        sdk_root: canonical_sdk.to_string_lossy().into_owned(),
        settings: settings_stamp.clone(),
        swift_sdk_manifest: swift_sdk_stamp.cloned(),
        compat: compat.clone(),
    };
    let Ok(bytes) = serde_json::to_vec(&record) else {
        return;
    };
    drop(crate::release::write_atomic_bytes(
        &subdir_root.path().join(cache_file_name),
        &bytes,
    ));
}

/// Inspects a `darwin.artifactbundle` root directory for its active `iOS` SDK version and
/// underlying Swift compiler version.
#[must_use]
pub fn probe_darwin_sdk_compat(darwin_sdk_root: &Path) -> Option<SdkSwiftCompatInfo> {
    if !darwin_sdk_root.is_dir() {
        return None;
    }
    for sdk_root in collect_sdk_root_candidates(darwin_sdk_root) {
        if let Some(compat) = probe_sdk_root_compat(&sdk_root) {
            return Some(compat);
        }
    }
    None
}

/// Probes `darwin_sdk_root` with an XDG cache slot under `cache_base` keyed by the canonical SDK
/// path and `SDKSettings.json` size and mtime, skipping `.swiftinterface` header scans on hits.
#[must_use]
pub fn probe_darwin_sdk_compat_cached(
    darwin_sdk_root: &Path,
    cache_base: Option<&Path>,
) -> Option<SdkSwiftCompatInfo> {
    let Some(cache_dir) = cache_base else {
        return probe_darwin_sdk_compat(darwin_sdk_root);
    };
    if !darwin_sdk_root.is_dir() {
        return None;
    }
    let canonical_bundle =
        fs::canonicalize(darwin_sdk_root).unwrap_or_else(|_| darwin_sdk_root.to_path_buf());
    let swift_sdk_stamp = read_metadata_stamp(&darwin_sdk_root.join("swift-sdk.json"));
    let cache_file_name = sdk_compat_cache_key(&canonical_bundle);
    if let Some((canonical_sdk, settings_stamp)) = find_first_sdk_root_with_stamp(darwin_sdk_root)
        && let Some(hit) = load_cached_sdk_compat(
            cache_dir,
            &cache_file_name,
            &canonical_sdk,
            &settings_stamp,
            swift_sdk_stamp.as_ref(),
        )
    {
        return Some(hit);
    }
    for sdk_root in collect_sdk_root_candidates(darwin_sdk_root) {
        if let Some(compat) = probe_sdk_root_compat(&sdk_root)
            && let Some(settings_stamp) = read_metadata_stamp(&sdk_root.join("SDKSettings.json"))
        {
            let canonical_sdk = fs::canonicalize(&sdk_root).unwrap_or(sdk_root);
            store_cached_sdk_compat(
                cache_dir,
                &cache_file_name,
                &canonical_sdk,
                &settings_stamp,
                swift_sdk_stamp.as_ref(),
                &compat,
            );
            return Some(compat);
        }
    }
    None
}

fn is_swift_if_or_elseif_directive(trimmed: &str) -> bool {
    for kw in ["#if", "#elseif"] {
        if let Some(rest) = trimmed.strip_prefix(kw)
            && rest.starts_with(|ch: char| ch == '(' || ch.is_ascii_whitespace())
        {
            return true;
        }
    }
    false
}

fn preceded_by_ident_char(text: &str, idx: usize) -> bool {
    text.get(..idx)
        .and_then(|prefix| prefix.chars().next_back())
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn parse_compiler_predicate(arg: &str) -> Option<(bool, (u32, u32))> {
    let trimmed = arg.trim();
    let (is_ge, ver_raw) = if let Some(rest) = trimmed.strip_prefix(">=") {
        (true, rest.trim())
    } else {
        let rest = trimmed.strip_prefix('<')?;
        (false, rest.trim())
    };
    if ver_raw.is_empty() || !ver_raw.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    Some((is_ge, parse_major_minor(ver_raw)?))
}

fn format_compiler_replacement(
    is_ge: bool,
    sdk_version: Option<&str>,
    sdk_swift_version: (u32, u32),
) -> String {
    let truth = if is_ge { "false" } else { "true" };
    let safe_sdk: String = sdk_version
        .map_or_default(str::trim)
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        .collect();
    let (maj, min) = sdk_swift_version;
    if safe_sdk.is_empty() {
        format!("{truth} /* xdev: Swift {maj}.{min} SDK */")
    } else {
        format!("{truth} /* xdev: SDK {safe_sdk} (Swift {maj}.{min}) */")
    }
}

fn rewrite_compiler_guards_in_code(
    code_part: &str,
    sdk_version: Option<&str>,
    sdk_swift_version: (u32, u32),
) -> Option<String> {
    let mut out = String::with_capacity(code_part.len() + 32);
    let mut cursor = 0usize;
    let mut changed = false;

    while let Some(rest) = code_part.get(cursor..) {
        let Some(rel_idx) = rest.find("compiler(") else {
            break;
        };
        let abs_idx = cursor + rel_idx;
        let open_end = abs_idx + "compiler(".len();
        if preceded_by_ident_char(code_part, abs_idx) {
            if let Some(chunk) = code_part.get(cursor..open_end) {
                out.push_str(chunk);
            }
            cursor = open_end;
            continue;
        }
        let Some(after_open) = code_part.get(open_end..) else {
            break;
        };
        let Some(close_rel) = after_open.find(')') else {
            break;
        };
        let Some(arg) = after_open.get(..close_rel) else {
            break;
        };
        let token_end = open_end + close_rel + 1;
        if let Some((is_ge, req_ver)) = parse_compiler_predicate(arg)
            && req_ver > sdk_swift_version
        {
            if let Some(prefix) = code_part.get(cursor..abs_idx) {
                out.push_str(prefix);
            }
            out.push_str(&format_compiler_replacement(
                is_ge,
                sdk_version,
                sdk_swift_version,
            ));
            changed = true;
        } else if let Some(verbatim) = code_part.get(cursor..token_end) {
            out.push_str(verbatim);
        }
        cursor = token_end;
    }

    if !changed {
        return None;
    }
    if let Some(tail) = code_part.get(cursor..) {
        out.push_str(tail);
    }
    Some(out)
}

fn extract_available_ios_version(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    if !(trimmed.starts_with("if #available(")
        || trimmed.starts_with("guard #available(")
        || trimmed.starts_with("@available("))
    {
        return None;
    }
    let (_, after) = trimmed.split_once("iOS ")?;
    let ver: String = after
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    parse_major_minor(&ver)
}

fn next_code_line<'a>(lines: &[&'a str], start: usize) -> Option<&'a str> {
    let mut idx = start;
    while let Some(line) = lines.get(idx) {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with("//") {
            return Some(trimmed);
        }
        idx += 1;
    }
    None
}

/// Rewrites Swift preprocessor `compiler(...)` guards that exceed the active Darwin SDK's Swift
/// compiler version or `#available(iOS ...)` gates that exceed `sdk_version`.
#[must_use]
pub fn adapt_swift_source_for_sdk<'a>(
    raw: &'a str,
    sdk_version: Option<&str>,
    sdk_swift_version: Option<(u32, u32)>,
) -> Cow<'a, str> {
    if !raw.contains("compiler(") {
        return Cow::Borrowed(raw);
    }
    let sdk_ios = sdk_version.and_then(parse_major_minor);
    let effective_swift =
        sdk_swift_version.or_else(|| sdk_ios.and_then(infer_sdk_swift_ceiling_from_ios_version));
    if sdk_ios.is_none() && effective_swift.is_none() {
        return Cow::Borrowed(raw);
    }

    let lines: Vec<&str> = raw.lines().collect();
    let mut changed = false;
    let mut out = String::with_capacity(raw.len());
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let rewritten = is_swift_if_or_elseif_directive(trimmed).then(|| {
            adapt_directive_line(
                line,
                trimmed,
                &lines,
                idx,
                sdk_version,
                sdk_ios,
                effective_swift,
            )
        });
        if let Some(Some(new_line)) = rewritten {
            out.push_str(&new_line);
            out.push('\n');
            changed = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }

    if !changed {
        return Cow::Borrowed(raw);
    }
    if !raw.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    Cow::Owned(out)
}

fn adapt_directive_line(
    line: &str,
    trimmed: &str,
    lines: &[&str],
    idx: usize,
    sdk_version: Option<&str>,
    sdk_ios: Option<(u32, u32)>,
    effective_swift: Option<(u32, u32)>,
) -> Option<String> {
    let (code_part, comment_part) = match line.split_once("//") {
        Some((code, comment)) => (code, Some(comment)),
        None => (line, None),
    };
    if !code_part.contains("compiler(") {
        return None;
    }
    if let Some(swift_ver) = effective_swift
        && let Some(mut rewritten_code) =
            rewrite_compiler_guards_in_code(code_part, sdk_version, swift_ver)
    {
        if let Some(comment) = comment_part {
            rewritten_code.push_str("//");
            rewritten_code.push_str(comment);
        }
        return Some(rewritten_code);
    }
    if trimmed.starts_with("#if ")
        && let Some((sdk_maj, sdk_min)) = sdk_ios
        && let Some(next) = next_code_line(lines, idx + 1)
        && let Some((req_maj, req_min)) = extract_available_ios_version(next)
        && (req_maj, req_min) > (sdk_maj, sdk_min)
    {
        return Some(format!(
            "#if false // xdev: requires iOS {req_maj}.{req_min}+ SDK (active SDK {sdk_maj}.{sdk_min})"
        ));
    }
    None
}

fn non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
}

fn is_single_checkout_name(name: &str) -> bool {
    if name.is_empty()
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
        || name == "."
        || name == ".."
    {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn process_checkout_swift_file(
    root: &SafeOutputRoot,
    abs_path: &Path,
    rel_path: &Path,
    sdk_version: &str,
    sdk_swift_version: Option<(u32, u32)>,
) -> Result<bool, XdevError> {
    let Some(bytes) = read_bounded_regular_file(abs_path, MAX_SWIFT_SOURCE_BYTES) else {
        return Ok(false);
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(false);
    };
    let Cow::Owned(adapted) =
        adapt_swift_source_for_sdk(&text, Some(sdk_version), sdk_swift_version)
    else {
        return Ok(false);
    };
    root.write_if_changed(rel_path, adapted.as_bytes())?;
    Ok(true)
}

fn record_adapted_checkouts_stamp(
    scratch_dir: &Path,
    adapted_pkgs: &BTreeSet<String>,
) -> Result<(), XdevError> {
    let mut merged = adapted_pkgs.clone();
    let stamp_path = scratch_dir.join(ADAPTED_CHECKOUTS_STAMP_FILE);
    if let Some(existing) = read_bounded_regular_file(&stamp_path, MAX_STAMP_FILE_BYTES)
        && let Ok(text) = std::str::from_utf8(&existing)
    {
        for line in text.lines() {
            let trimmed = line.trim();
            if is_single_checkout_name(trimmed) {
                merged.insert(trimmed.to_owned());
            }
        }
    }
    let mut body = String::new();
    for name in merged {
        body.push_str(&name);
        body.push('\n');
    }
    let scratch_root = SafeOutputRoot::open_or_create(scratch_dir)?;
    scratch_root.write_if_changed(Path::new(ADAPTED_CHECKOUTS_STAMP_FILE), body.as_bytes())?;
    Ok(())
}

/// Walks a `SwiftPM` `.build/checkouts` directory inside [`SafeOutputRoot`] and atomically adapts
/// incompatible `.swift` files for the active Darwin SDK, recording adapted package names in
/// `<scratch>/.xdev-adapted-checkouts.txt`.
///
/// # Errors
///
/// Returns [`XdevError`] when `checkouts_dir` is a symlink/non-directory or filesystem I/O fails.
pub fn adapt_swift_checkouts_dir(
    checkouts_dir: &Path,
    sdk_version: &str,
    sdk_swift_version: Option<(u32, u32)>,
) -> Result<Vec<String>, XdevError> {
    match fs::symlink_metadata(checkouts_dir) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(XdevError::io(checkouts_dir, &err)),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "refusing symlinked or non-directory SwiftPM checkouts dir: {}",
                    checkouts_dir.display()
                ),
            ));
        }
        Ok(_) => {}
    }

    let root = SafeOutputRoot::open_or_create(checkouts_dir)?;
    let mut stack = vec![(root.path().to_path_buf(), PathBuf::new(), 0usize)];
    let mut files_scanned = 0usize;
    let mut adapted_pkgs = BTreeSet::new();

    while let Some((abs_dir, rel_dir, depth)) = stack.pop() {
        if depth > MAX_CHECKOUT_DEPTH || files_scanned >= MAX_CHECKOUT_SWIFT_FILES {
            continue;
        }
        let mut entries: Vec<_> = fs::read_dir(&abs_dir)
            .map_err(|err| XdevError::io(&abs_dir, &err))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| XdevError::io(&abs_dir, &err))?;
        entries.sort_by_key(fs::DirEntry::file_name);

        for entry in entries {
            if files_scanned >= MAX_CHECKOUT_SWIFT_FILES {
                break;
            }
            let name_os = entry.file_name();
            let entry_abs = entry.path();
            let meta =
                fs::symlink_metadata(&entry_abs).map_err(|err| XdevError::io(&entry_abs, &err))?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let entry_rel = rel_dir.join(&name_os);
            if meta.is_dir() {
                let name = name_os.to_string_lossy();
                if name != ".git" && name != ".build" {
                    stack.push((entry_abs, entry_rel, depth + 1));
                }
            } else if meta.is_file()
                && entry_abs.extension().and_then(|ext| ext.to_str()) == Some("swift")
            {
                files_scanned += 1;
                if process_checkout_swift_file(
                    &root,
                    &entry_abs,
                    &entry_rel,
                    sdk_version,
                    sdk_swift_version,
                )? && let Some(Component::Normal(top)) = entry_rel.components().next()
                {
                    adapted_pkgs.insert(top.to_string_lossy().into_owned());
                }
            }
        }
    }

    if !adapted_pkgs.is_empty()
        && let Some(scratch_dir) = checkouts_dir.parent()
        && non_symlink_dir(scratch_dir)
    {
        record_adapted_checkouts_stamp(scratch_dir, &adapted_pkgs)?;
    }
    Ok(adapted_pkgs.into_iter().collect())
}

struct AdaptSdkSwiftArgs {
    sdk_version: String,
    sdk_swift_version: Option<(u32, u32)>,
    checkouts_dir: PathBuf,
}

fn parse_adapt_sdk_swift_args(args: &[String]) -> Result<AdaptSdkSwiftArgs, String> {
    let mut sdk_version: Option<String> = None;
    let mut sdk_swift_raw: Option<String> = None;
    let mut checkouts_dir: Option<PathBuf> = None;
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        if let Some(val) = arg.strip_prefix("--sdk-version=") {
            sdk_version = Some(val.to_owned());
        } else if arg == "--sdk-version" {
            idx += 1;
            let Some(val) = args.get(idx) else {
                return Err("missing value for --sdk-version".to_owned());
            };
            sdk_version = Some(val.clone());
        } else if let Some(val) = arg.strip_prefix("--sdk-swift-version=") {
            sdk_swift_raw = Some(val.to_owned());
        } else if arg == "--sdk-swift-version" {
            idx += 1;
            let Some(val) = args.get(idx) else {
                return Err("missing value for --sdk-swift-version".to_owned());
            };
            sdk_swift_raw = Some(val.clone());
        } else if arg.starts_with('-') {
            return Err(format!("unknown option: {arg}"));
        } else if checkouts_dir.is_none() {
            checkouts_dir = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected extra argument: {arg}"));
        }
        idx += 1;
    }

    let Some(ver) = sdk_version.filter(|v| !v.trim().is_empty()) else {
        return Err("missing required --sdk-version <version>".to_owned());
    };
    let Some(dir) = checkouts_dir else {
        return Err("missing required <checkouts-dir> path".to_owned());
    };
    let sdk_swift_version = match sdk_swift_raw {
        Some(raw) => Some(
            parse_major_minor(&raw)
                .ok_or_else(|| format!("invalid --sdk-swift-version '{raw}'"))?,
        ),
        None => None,
    };
    Ok(AdaptSdkSwiftArgs {
        sdk_version: ver,
        sdk_swift_version,
        checkouts_dir: dir,
    })
}

/// CLI entrypoint for `xdev __darwin-tool adapt-sdk-swift --sdk-version <ver>
/// [--sdk-swift-version <maj.min>] <checkouts-dir>`.
pub fn run_adapt_sdk_swift_tool(args: &[String], stderr: &mut dyn Write) -> u8 {
    let parsed = match parse_adapt_sdk_swift_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            drop(writeln!(
                stderr,
                "xdev __darwin-tool adapt-sdk-swift: {msg}"
            ));
            return 1;
        }
    };
    if let Err(err) = adapt_swift_checkouts_dir(
        &parsed.checkouts_dir,
        &parsed.sdk_version,
        parsed.sdk_swift_version,
    ) {
        drop(writeln!(
            stderr,
            "xdev __darwin-tool adapt-sdk-swift: {err}"
        ));
        return 1;
    }
    0
}

/// Removes checkout directories previously modified for Darwin SDK compatibility so `SwiftPM`
/// re-checks them out cleanly after `Package.swift` dependencies change.
///
/// # Errors
///
/// Returns [`XdevError`] when removing recorded non-symlink checkout directories or clearing the
/// stamp file fails.
pub fn cleanup_adapted_checkouts_on_dep_change(dot_build_dir: &Path) -> Result<(), XdevError> {
    if !non_symlink_dir(dot_build_dir) {
        return Ok(());
    }
    let stamp_path = dot_build_dir.join(ADAPTED_CHECKOUTS_STAMP_FILE);
    let Some(bytes) = read_bounded_regular_file(&stamp_path, MAX_STAMP_FILE_BYTES) else {
        return Ok(());
    };
    let checkouts_dir = dot_build_dir.join("checkouts");
    if non_symlink_dir(&checkouts_dir)
        && let Ok(text) = std::str::from_utf8(&bytes)
    {
        for line in text.lines() {
            let name = line.trim();
            if !is_single_checkout_name(name) {
                continue;
            }
            let target = checkouts_dir.join(name);
            if non_symlink_dir(&target) {
                fs::remove_dir_all(&target).map_err(|err| XdevError::io(&target, &err))?;
            }
        }
    }
    if let Ok(meta) = fs::symlink_metadata(&stamp_path)
        && meta.is_file()
        && !meta.file_type().is_symlink()
    {
        fs::remove_file(&stamp_path).map_err(|err| XdevError::io(&stamp_path, &err))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn adapts_posthog_memory_exception_reporter_and_autocapture_on_ios_26_5_sdk() {
        let reporter = concat!(
            "// `MemoryExceptionDiagnostic` ships in the iOS 27 SDK (Swift 6.4)\n",
            "#if os(iOS) && !targetEnvironment(macCatalyst) && compiler(>=6.4)\n",
            "    import MetricKit\n",
            "    final class PostHogMemoryExceptionReporter: NSObject {}\n",
            "#endif\n",
        );
        let adapted_reporter = adapt_swift_source_for_sdk(reporter, Some("26.5"), Some((6, 3)));
        assert!(adapted_reporter.contains(
            "#if os(iOS) && !targetEnvironment(macCatalyst) && false /* xdev: SDK 26.5 (Swift 6.3) */"
        ));
        assert!(matches!(
            adapt_swift_source_for_sdk(adapted_reporter.as_ref(), Some("26.5"), Some((6, 3))),
            Cow::Borrowed(_)
        ));

        let autocapture = concat!(
            "        #if os(iOS) && !targetEnvironment(macCatalyst) && compiler(>=6.4)\n",
            "            private var memoryExceptionReporter: PostHogMemoryExceptionReporter?\n",
            "        #endif\n",
            "                #if os(iOS) && !targetEnvironment(macCatalyst) && compiler(>=6.4)\n",
            "                    memoryExceptionReporter?.stop()\n",
            "                #endif\n",
            "            #if os(iOS) && !targetEnvironment(macCatalyst) && compiler(>=6.4)\n",
            "                if #available(iOS 27.0, *) {}\n",
            "            #endif\n",
        );
        let adapted_autocapture =
            adapt_swift_source_for_sdk(autocapture, Some("26.5"), Some((6, 3)));
        assert_eq!(
            adapted_autocapture
                .matches("false /* xdev: SDK 26.5 (Swift 6.3) */")
                .count(),
            3
        );
        assert!(!adapted_autocapture.contains("compiler(>=6.4)"));

        let glass = "#if compiler(>=6.2)\n    if #available(iOS 26.0, *) {}\n#endif\n";
        assert!(matches!(
            adapt_swift_source_for_sdk(glass, Some("26.5"), Some((6, 3))),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn preserves_compiler_6_4_on_ios_27_swift_6_4_sdk() {
        let src = concat!(
            "#if os(iOS) && !targetEnvironment(macCatalyst) && compiler(>=6.4)\n",
            "    import MetricKit\n",
            "#endif\n",
        );
        assert!(matches!(
            adapt_swift_source_for_sdk(src, Some("27.0"), Some((6, 4))),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            adapt_swift_source_for_sdk(src, Some("27.0"), None),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn handles_elseif_negated_and_less_than_compiler_guards_and_comments() {
        let src = concat!(
            "// #if compiler(>=6.4) inside comment stays untouched\n",
            "#if os(iOS) && !compiler(>=6.4) // keep trailing comment\n",
            "let a = 1\n",
            "#elseif(compiler( >= 6.4 ) && compiler(<6.4))\n",
            "let b = 2\n",
            "#elseif my_compiler(>=6.4)\n",
            "let c = 3\n",
            "#endif\n",
        );
        let adapted = adapt_swift_source_for_sdk(src, Some("26.5"), None);
        assert!(adapted.contains("// #if compiler(>=6.4) inside comment stays untouched\n"));
        assert!(adapted.contains(
            "#if os(iOS) && !false /* xdev: SDK 26.5 (Swift 6.3) */ // keep trailing comment\n"
        ));
        assert!(
            adapted.contains(
                "#elseif(false /* xdev: SDK 26.5 (Swift 6.3) */ && true /* xdev: SDK 26.5 (Swift 6.3) */)\n"
            )
        );
        assert!(adapted.contains("#elseif my_compiler(>=6.4)\n"));
        assert!(matches!(
            adapt_swift_source_for_sdk(adapted.as_ref(), Some("26.5"), None),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn probes_darwin_sdk_compat_from_swiftinterface_and_falls_back_to_sdk_version() {
        let dir = TempDir::new().unwrap();
        let sdk_bundle = dir.path().join("darwin.artifactbundle");
        let ios_sdk =
            sdk_bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
        let uikit_dir =
            ios_sdk.join("System/Library/Frameworks/UIKit.framework/Modules/UIKit.swiftmodule");
        fs::create_dir_all(&uikit_dir).unwrap();
        fs::write(ios_sdk.join("SDKSettings.json"), r#"{"Version":"26.5"}"#).unwrap();
        let iface = uikit_dir.join("arm64e-apple-ios.swiftinterface");
        fs::write(
            &iface,
            "// swift-interface-format-version: 1.0\n// swift-compiler-version: Apple Swift version 6.3.2 effective-5.10\nimport Foundation\n",
        )
        .unwrap();

        let probed = probe_darwin_sdk_compat(&sdk_bundle).unwrap();
        assert_eq!(
            probed,
            SdkSwiftCompatInfo {
                sdk_version: "26.5".to_owned(),
                sdk_swift_version: Some((6, 3)),
            }
        );

        fs::remove_file(&iface).unwrap();
        let fallback = probe_darwin_sdk_compat(&sdk_bundle).unwrap();
        assert_eq!(
            fallback,
            SdkSwiftCompatInfo {
                sdk_version: "26.5".to_owned(),
                sdk_swift_version: Some((6, 3)),
            }
        );

        fs::write(ios_sdk.join("SDKSettings.json"), r#"{"Version":"27.0"}"#).unwrap();
        assert_eq!(
            probe_darwin_sdk_compat(&sdk_bundle),
            Some(SdkSwiftCompatInfo {
                sdk_version: "27.0".to_owned(),
                sdk_swift_version: None,
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn adapts_readonly_0464_checkouts_skips_symlinks_and_cleans_on_dep_change() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = TempDir::new().unwrap();
        let dot_build = dir.path().join(".build");
        let checkouts = dot_build.join("checkouts");
        let posthog = checkouts.join("posthog-ios/PostHog");
        let reachability = checkouts.join("Reachability.swift/Sources");
        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&posthog).unwrap();
        fs::create_dir_all(&reachability).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let reporter = posthog.join("Reporter.swift");
        fs::write(
            &reporter,
            "#if os(iOS) && compiler(>=6.4)\nimport MetricKit\n#endif\n",
        )
        .unwrap();
        fs::set_permissions(&reporter, fs::Permissions::from_mode(0o464)).unwrap();

        let untouched = reachability.join("Reachability.swift");
        fs::write(&untouched, "public final class Reachability {}\n").unwrap();
        fs::set_permissions(&untouched, fs::Permissions::from_mode(0o444)).unwrap();

        let outside_swift = outside_dir.join("Secret.swift");
        fs::write(&outside_swift, "#if compiler(>=6.4)\nlet x = 1\n#endif\n").unwrap();
        symlink(&outside_swift, checkouts.join("posthog-ios/Linked.swift")).unwrap();
        symlink(&outside_dir, checkouts.join("linked-pkg")).unwrap();

        // The checkout is its own source, so no later build could repair it.
        let before = xdev_core::overlay::staged_files_synced();
        let adapted = adapt_swift_checkouts_dir(&checkouts, "26.5", Some((6, 3))).unwrap();
        assert_eq!(adapted, vec!["posthog-ios".to_owned()]);
        assert_eq!(xdev_core::overlay::staged_files_synced(), before + 2);
        assert!(
            fs::read_to_string(&reporter)
                .unwrap()
                .contains("false /* xdev: SDK 26.5 (Swift 6.3) */")
        );
        assert_eq!(
            fs::metadata(&untouched).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert_eq!(
            fs::read_to_string(&outside_swift).unwrap(),
            "#if compiler(>=6.4)\nlet x = 1\n#endif\n"
        );

        let stamp_path = dot_build.join(ADAPTED_CHECKOUTS_STAMP_FILE);
        assert_eq!(fs::read_to_string(&stamp_path).unwrap(), "posthog-ios\n");

        fs::write(&stamp_path, "posthog-ios\n../outside\n").unwrap();
        cleanup_adapted_checkouts_on_dep_change(&dot_build).unwrap();

        assert!(!checkouts.join("posthog-ios").exists());
        assert!(checkouts.join("Reachability.swift").exists());
        assert!(outside_dir.exists());
        assert!(outside_swift.is_file());
        assert!(!stamp_path.exists());
    }

    #[test]
    fn caches_darwin_sdk_compat_in_xdg_cache_and_invalidates_on_settings_change() {
        let dir = TempDir::new().unwrap();
        let cache_base = dir.path().join("xdg-cache/xdev");
        let sdk_bundle = dir.path().join("darwin.artifactbundle");
        let ios_sdk =
            sdk_bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
        let uikit_dir =
            ios_sdk.join("System/Library/Frameworks/UIKit.framework/Modules/UIKit.swiftmodule");
        fs::create_dir_all(&uikit_dir).unwrap();
        let settings_path = ios_sdk.join("SDKSettings.json");
        fs::write(&settings_path, r#"{"Version":"26.5"}"#).unwrap();
        let iface = uikit_dir.join("arm64e-apple-ios.swiftinterface");
        fs::write(
            &iface,
            "// swift-interface-format-version: 1.0\n// swift-compiler-version: Apple Swift version 6.3.2\n",
        )
        .unwrap();

        let cold = probe_darwin_sdk_compat_cached(&sdk_bundle, Some(&cache_base)).unwrap();
        assert_eq!(
            cold,
            SdkSwiftCompatInfo {
                sdk_version: "26.5".to_owned(),
                sdk_swift_version: Some((6, 3)),
            }
        );

        let cache_entries: Vec<PathBuf> = fs::read_dir(cache_base.join("sdk-compat"))
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .collect();
        assert_eq!(cache_entries.len(), 1);

        // Overwrite .swiftinterface with a conflicting compiler version while keeping
        // SDKSettings.json unchanged; cache hit must return cached Swift 6.3 without scanning.
        fs::write(
            &iface,
            "// swift-interface-format-version: 1.0\n// swift-compiler-version: Apple Swift version 6.2.1\n",
        )
        .unwrap();
        let warm = probe_darwin_sdk_compat_cached(&sdk_bundle, Some(&cache_base)).unwrap();
        assert_eq!(warm, cold);

        // Changing SDKSettings.json size invalidates the cache entry and re-probes headers.
        fs::write(
            &settings_path,
            r#"{"Version":"26.5","CanonicalName":"iphoneos26.5"}"#,
        )
        .unwrap();
        let refreshed = probe_darwin_sdk_compat_cached(&sdk_bundle, Some(&cache_base)).unwrap();
        assert_eq!(
            refreshed,
            SdkSwiftCompatInfo {
                sdk_version: "26.5".to_owned(),
                sdk_swift_version: Some((6, 2)),
            }
        );
    }
}
