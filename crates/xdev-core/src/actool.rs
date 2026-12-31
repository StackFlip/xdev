//! Pure-Rust Apple Asset Catalog tool (`actool`) compatibility implementation.
//!
//! Implements `--version`, `--generate-swift-asset-symbols` / `--generate-objc-asset-symbols` /
//! `--generate-asset-symbol-index`, and `--compile` (bitmap asset staging, optional vector
//! rasterization callback, partial `Info.plist`, and ld64 dependency info) for Linux Swift Build.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read as _, Write};
use std::path::{Component, Path, PathBuf};

use plist::{Dictionary, Value as PlistValue};
use serde_json::Value as JsonValue;

use crate::car::{
    CSI_FLAG_AUTOMATIC, CSI_FLAG_FROM_VECTOR, CSI_FLAG_PRESERVED, CSI_FLAG_TEMPLATE,
    CarAppIconEntry, CarAppearance, CarAsset, CarColorRendition, CarColorSpace, CarCompileOptions,
    CarIdiom, CarImageContent, CarImageRendition, compile_car, jpeg, vector,
};
use crate::png_codec::{RgbaImage, decode_png, downsample_rgba, encode_png};
use crate::vector_pool::{convert_ordered, vector_workers};

/// Emulated `actool` bundle version reported via `--version`.
pub const ACTOOL_BUNDLE_VERSION: &str = "25098";

/// Emulated `actool` short version reported via `--version`.
pub const ACTOOL_SHORT_VERSION: &str = "27.0";

/// Optional callback invoked by `actool --compile` to rasterize `.svg` / `.pdf` vector assets
/// into PNGs at scale `1`, `2`, or `3`.
///
/// Several threads call it at once, always with a different output path.
pub type VectorRasterizer<'a> = &'a (dyn Fn(&Path, &Path, u8) -> bool + Sync);

const ACTOOL_DEPTH_MAX: usize = 16;
const ACTOOL_ENTRIES_MAX: usize = 16_384;
const CONTENTS_JSON_BYTES_MAX: u64 = 2 * 1024 * 1024;
const ASSET_FILE_BYTES_MAX: u64 = 64 * 1024 * 1024;

const VALUE_FLAGS: &[&str] = &[
    "--compile",
    "--output-format",
    "--export-dependency-info",
    "--output-partial-info-plist",
    "--minimum-deployment-target",
    "--platform",
    "--app-icon",
    "--accent-color",
    "--bundle-identifier",
    "--generate-swift-asset-symbols",
    "--generate-objc-asset-symbols",
    "--generate-asset-symbol-index",
    "--generate-swift-asset-symbol-extensions",
    "--enable-on-demand-resources",
    "--development-region",
    "--target-device",
    "--alternate-app-icon",
    "--launch-image",
    "--widget-background-color",
    "--include-language",
    "--sticker-pack-strings-file",
    "--standalone-icon-behavior",
    "--ui-framework-family",
    "--lightweight-asset-runtime-mode",
    "--flattened-app-icon-path",
    "--filter-for-device-model",
    "--filter-for-device-os-version",
    "--filter-for-thinning-device-configuration",
    "--asset-pack-output-specifications",
    "--leaderboard-identifier-prefix",
    "--leaderboard-set-identifier-prefix",
];

const SWIFT_KEYWORDS: &[&str] = &[
    "associatedtype",
    "borrowing",
    "class",
    "consuming",
    "deinit",
    "enum",
    "extension",
    "fileprivate",
    "func",
    "import",
    "init",
    "inout",
    "internal",
    "let",
    "nonisolated",
    "open",
    "operator",
    "private",
    "precedencegroup",
    "protocol",
    "public",
    "rethrows",
    "static",
    "struct",
    "subscript",
    "typealias",
    "var",
    "break",
    "case",
    "catch",
    "continue",
    "default",
    "defer",
    "do",
    "else",
    "fallthrough",
    "for",
    "guard",
    "if",
    "in",
    "repeat",
    "return",
    "throw",
    "switch",
    "where",
    "while",
    "Any",
    "as",
    "await",
    "false",
    "is",
    "nil",
    "self",
    "Self",
    "super",
    "throws",
    "true",
    "try",
];

#[derive(Debug, Default)]
struct ActoolArgs {
    catalogs: Vec<PathBuf>,
    options: BTreeMap<String, Vec<String>>,
}

impl ActoolArgs {
    fn last(&self, flag: &str) -> Option<&str> {
        self.options
            .get(flag)
            .and_then(|vals| vals.last())
            .map(String::as_str)
    }

    fn all(&self, flag: &str) -> &[String] {
        self.options.get(flag).map_or(&[], Vec::as_slice)
    }

    fn has(&self, flag: &str) -> bool {
        self.options.contains_key(flag)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetKind {
    Color,
    Image,
    AppIcon,
}

#[derive(Debug, Clone)]
struct CatalogAsset {
    name: String,
    relative_path: String,
    kind: AssetKind,
    has_defined_colors: bool,
    catalog_path: PathBuf,
    dir: PathBuf,
}

#[derive(Debug)]
struct WalkItem {
    dir: PathBuf,
    ns_prefix: String,
    rel_path: String,
    catalog_path: PathBuf,
    depth: usize,
}

/// Executes `actool` (`--version`, asset symbol generation, or `--compile`).
///
/// Writes Apple `actool` structured plist / compilation-results sections to `stdout` and errors
/// to both `stdout` and `stderr`, returning `0` on success or `1` on failure.
pub fn run_actool(
    args: &[String],
    rasterize: Option<VectorRasterizer<'_>>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let parsed = match parse_actool_args(args) {
        Ok(val) => val,
        Err(msg) => return emit_actool_error(&msg, stdout, stderr),
    };

    if parsed.has("--version") {
        return match emit_version_plist(parsed.last("--output-format"), stdout) {
            Ok(()) => 0,
            Err(msg) => emit_actool_error(&msg, stdout, stderr),
        };
    }

    let result = dispatch_actool_build(&parsed, rasterize, stdout);
    match result {
        Ok(()) => 0,
        Err(msg) => emit_actool_error(&msg, stdout, stderr),
    }
}

fn emit_actool_error(msg: &str, stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    let text = format!("/* com.apple.actool.errors */\n: error: {msg}\n\n");
    drop(stdout.write_all(text.as_bytes()));
    drop(stderr.write_all(text.as_bytes()));
    1
}

fn parse_actool_args(args: &[String]) -> Result<ActoolArgs, String> {
    let mut parsed = ActoolArgs::default();
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        if let Some((flag, rhs)) = arg.split_once('=')
            && flag.starts_with("--")
        {
            if VALUE_FLAGS.contains(&flag) && rhs.is_empty() {
                return Err(format!("missing value for {flag}"));
            }
            parsed
                .options
                .entry(flag.to_owned())
                .or_default()
                .push(rhs.to_owned());
            idx += 1;
            continue;
        }
        if VALUE_FLAGS.contains(&arg.as_str()) {
            let val = args
                .get(idx + 1)
                .ok_or_else(|| format!("missing value for {arg}"))?;
            parsed
                .options
                .entry(arg.clone())
                .or_default()
                .push(val.clone());
            idx += 2;
        } else if arg.starts_with("--") {
            parsed
                .options
                .entry(arg.clone())
                .or_default()
                .push(String::new());
            idx += 1;
        } else {
            parsed.catalogs.push(PathBuf::from(arg));
            idx += 1;
        }
    }
    Ok(parsed)
}

fn emit_version_plist(output_format: Option<&str>, stdout: &mut dyn Write) -> Result<(), String> {
    let mut version_dict = Dictionary::new();
    version_dict.insert(
        "bundle-version".to_owned(),
        PlistValue::String(ACTOOL_BUNDLE_VERSION.to_owned()),
    );
    version_dict.insert(
        "short-bundle-version".to_owned(),
        PlistValue::String(ACTOOL_SHORT_VERSION.to_owned()),
    );
    let mut root = Dictionary::new();
    root.insert(
        "com.apple.actool.version".to_owned(),
        PlistValue::Dictionary(version_dict),
    );
    let plist_val = PlistValue::Dictionary(root);
    let mut bytes = Vec::new();
    if output_format == Some("binary1") {
        plist::to_writer_binary(&mut bytes, &plist_val)
            .map_err(|err| format!("failed serializing binary version plist: {err}"))?;
    } else {
        plist_val
            .to_writer_xml(&mut bytes)
            .map_err(|err| format!("failed serializing XML version plist: {err}"))?;
        bytes.push(b'\n');
    }
    stdout
        .write_all(&bytes)
        .and_then(|()| stdout.flush())
        .map_err(|err| format!("failed writing actool version output: {err}"))
}

fn dispatch_actool_build(
    parsed: &ActoolArgs,
    rasterize: Option<VectorRasterizer<'_>>,
    stdout: &mut dyn Write,
) -> Result<(), String> {
    let output_dir = parsed
        .last("--compile")
        .map(PathBuf::from)
        .ok_or_else(|| "--compile is required".to_owned())?;
    if parsed.catalogs.is_empty() {
        return Err("no .xcassets input".to_owned());
    }
    let resolved_catalogs = resolve_input_catalogs(&parsed.catalogs)?;
    fs::create_dir_all(&output_dir)
        .map_err(|err| format!("failed creating {}: {err}", output_dir.display()))?;

    let assets = collect_catalog_assets(&resolved_catalogs)?;
    let has_symbol_flag = [
        "--generate-swift-asset-symbols",
        "--generate-objc-asset-symbols",
        "--generate-asset-symbol-index",
    ]
    .iter()
    .any(|flag| parsed.has(flag));

    if has_symbol_flag {
        let written = generate_asset_symbols(parsed, &assets)?;
        return emit_compilation_results(&written, stdout);
    }

    let outputs = compile_catalogs(parsed, &resolved_catalogs, &assets, &output_dir, rasterize)?;
    emit_compilation_results(&outputs, stdout)
}

fn resolve_input_catalogs(raw: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::with_capacity(raw.len());
    for path in raw {
        let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if !resolved.is_dir() {
            return Err(format!("asset catalog not found: {}", path.display()));
        }
        out.push(resolved);
    }
    Ok(out)
}

fn read_json_bounded(path: &Path) -> Option<JsonValue> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if meta.len() > CONTENTS_JSON_BYTES_MAX {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(CONTENTS_JSON_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn folder_provides_namespace(folder: &Path) -> bool {
    let Some(json) = read_json_bounded(&folder.join("Contents.json")) else {
        return false;
    };
    json.get("properties")
        .and_then(|props| props.get("provides-namespace"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
}

fn colorset_has_defined_colors(dir: &Path) -> bool {
    let Some(json) = read_json_bounded(&dir.join("Contents.json")) else {
        return false;
    };
    json.get("colors")
        .and_then(JsonValue::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|entry| entry.get("color").is_some_and(JsonValue::is_object))
        })
}

fn scan_catalog_directory(
    item: &WalkItem,
    visited: &mut usize,
    found: &mut Vec<CatalogAsset>,
) -> Result<Vec<WalkItem>, String> {
    let entries = fs::read_dir(&item.dir)
        .map_err(|err| format!("failed reading {}: {err}", item.dir.display()))?;
    let mut children = Vec::new();
    for entry_res in entries {
        let entry =
            entry_res.map_err(|err| format!("failed reading {}: {err}", item.dir.display()))?;
        children.push(entry.path());
        *visited += 1;
        if *visited > ACTOOL_ENTRIES_MAX {
            return Err(format!(
                "asset catalog exceeds {ACTOOL_ENTRIES_MAX} entries"
            ));
        }
    }
    children.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    let mut subdirs = Vec::new();
    for child in children {
        let Some(file_name) = child.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(base) = child.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let rel = format!("{}/{file_name}", item.rel_path);
        match child.extension().and_then(|e| e.to_str()) {
            Some("colorset") => found.push(CatalogAsset {
                name: format!("{}{base}", item.ns_prefix),
                relative_path: rel,
                kind: AssetKind::Color,
                has_defined_colors: colorset_has_defined_colors(&child),
                catalog_path: item.catalog_path.clone(),
                dir: child,
            }),
            Some("imageset") => found.push(CatalogAsset {
                name: format!("{}{base}", item.ns_prefix),
                relative_path: rel,
                kind: AssetKind::Image,
                has_defined_colors: false,
                catalog_path: item.catalog_path.clone(),
                dir: child,
            }),
            Some("appiconset") => found.push(CatalogAsset {
                name: format!("{}{base}", item.ns_prefix),
                relative_path: rel,
                kind: AssetKind::AppIcon,
                has_defined_colors: false,
                catalog_path: item.catalog_path.clone(),
                dir: child,
            }),
            None if child.is_dir() => {
                let next_prefix = if folder_provides_namespace(&child) {
                    format!("{}{base}/", item.ns_prefix)
                } else {
                    item.ns_prefix.clone()
                };
                subdirs.push(WalkItem {
                    dir: child,
                    ns_prefix: next_prefix,
                    rel_path: rel,
                    catalog_path: item.catalog_path.clone(),
                    depth: item.depth + 1,
                });
            }
            _ => {}
        }
    }
    Ok(subdirs)
}

fn collect_catalog_assets(catalogs: &[PathBuf]) -> Result<Vec<CatalogAsset>, String> {
    let mut found = Vec::new();
    let mut stack = Vec::new();
    for catalog in catalogs.iter().rev() {
        stack.push(WalkItem {
            dir: catalog.clone(),
            ns_prefix: String::new(),
            rel_path: ".".to_owned(),
            catalog_path: catalog.clone(),
            depth: 0,
        });
    }

    let mut visited = 0usize;
    while let Some(item) = stack.pop() {
        if item.depth >= ACTOOL_DEPTH_MAX {
            continue;
        }
        let subdirs = scan_catalog_directory(&item, &mut visited, &mut found)?;
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }
    Ok(found)
}

fn asset_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in name.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_all_upper_ascii_or_unicode(word: &str) -> bool {
    let mut has_cased = false;
    for ch in word.chars() {
        if ch.is_lowercase() {
            return false;
        }
        if ch.is_uppercase() {
            has_cased = true;
        }
    }
    has_cased
}

fn lower_first(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::new();
    for ch in first.to_lowercase() {
        out.push(ch);
    }
    out.push_str(chars.as_str());
    out
}

fn upper_first(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::new();
    for ch in first.to_uppercase() {
        out.push(ch);
    }
    out.push_str(chars.as_str());
    out
}

fn swift_asset_identifier(name: &str, quote_keywords: bool) -> String {
    let parts = asset_words(name);
    let Some(first) = parts.first() else {
        return "_".to_owned();
    };
    let head = if is_all_upper_ascii_or_unicode(first) {
        first.to_lowercase()
    } else {
        lower_first(first)
    };
    let mut joined = head;
    for part in parts.iter().skip(1) {
        joined.push_str(&upper_first(part));
    }
    let normalized = if joined.chars().next().is_some_and(char::is_numeric) {
        format!("_{joined}")
    } else {
        joined
    };
    if quote_keywords && SWIFT_KEYWORDS.contains(&normalized.as_str()) {
        format!("`{normalized}`")
    } else {
        normalized
    }
}

fn objc_asset_identifier(name: &str) -> String {
    asset_words(name)
        .iter()
        .map(|part| upper_first(part))
        .collect()
}

fn render_swift_symbol_extension(assets: &[CatalogAsset]) -> String {
    let mut lines = vec![
        "import Foundation".to_owned(),
        "#if canImport(DeveloperToolsSupport)".to_owned(),
        "import DeveloperToolsSupport".to_owned(),
        "#endif".to_owned(),
        String::new(),
        "#if SWIFT_PACKAGE".to_owned(),
        "private let resourceBundle = Foundation.Bundle.module".to_owned(),
        "#else".to_owned(),
        "private class ResourceBundleClass {}".to_owned(),
        "private let resourceBundle = Foundation.Bundle(for: ResourceBundleClass.self)".to_owned(),
        "#endif".to_owned(),
        String::new(),
    ];

    for (want_kind, class_name, mark, what) in [
        (AssetKind::Color, "ColorResource", "Color", "color"),
        (AssetKind::Image, "ImageResource", "Image", "image"),
    ] {
        let group: Vec<&CatalogAsset> = assets.iter().filter(|a| a.kind == want_kind).collect();
        if group.is_empty() {
            continue;
        }
        lines.push(format!("// MARK: - {mark} Symbols -\n"));
        lines.push("@available(iOS 17.0, macOS 14.0, tvOS 17.0, watchOS 10.0, *)".to_owned());
        lines.push(format!("extension DeveloperToolsSupport.{class_name} {{\n"));
        let mut seen = BTreeSet::new();
        for asset in group {
            let sym = swift_asset_identifier(&asset.name, true);
            if !seen.insert(sym.clone()) {
                continue;
            }
            lines.push(format!(
                "    /// The \"{}\" asset catalog {what} resource.",
                asset.name
            ));
            lines.push(format!(
                "    static let {sym} = DeveloperToolsSupport.{class_name}(name: \"{}\", bundle: resourceBundle)\n",
                asset.name
            ));
        }
        lines.push("}\n".to_owned());
    }
    lines.push(String::new());
    lines.join("\n")
}

fn render_objc_symbol_header(assets: &[CatalogAsset], bundle_id: &str) -> String {
    let mut lines = vec![
        "#import <Foundation/Foundation.h>".to_owned(),
        String::new(),
        "#if __has_attribute(swift_private)".to_owned(),
        "#define AC_SWIFT_PRIVATE __attribute__((swift_private))".to_owned(),
        "#else".to_owned(),
        "#define AC_SWIFT_PRIVATE".to_owned(),
        "#endif".to_owned(),
        String::new(),
        "/// The resource bundle ID.".to_owned(),
        format!("static NSString * const ACBundleID AC_SWIFT_PRIVATE = @\"{bundle_id}\";\n"),
    ];
    let mut seen = BTreeSet::new();
    for asset in assets
        .iter()
        .filter(|a| a.kind == AssetKind::Color)
        .chain(assets.iter().filter(|a| a.kind == AssetKind::Image))
    {
        let (what, prefix) = if asset.kind == AssetKind::Color {
            ("color", "ACColorName")
        } else {
            ("image", "ACImageName")
        };
        let sym = format!("{prefix}{}", objc_asset_identifier(&asset.name));
        if !seen.insert(sym.clone()) {
            continue;
        }
        lines.push(format!(
            "/// The \"{}\" asset catalog {what} resource.",
            asset.name
        ));
        lines.push(format!(
            "static NSString * const {sym} AC_SWIFT_PRIVATE = @\"{}\";\n",
            asset.name
        ));
    }
    lines.push("#undef AC_SWIFT_PRIVATE".to_owned());
    lines.push(String::new());
    lines.join("\n")
}

fn build_symbol_index_plist(assets: &[CatalogAsset]) -> Result<Vec<u8>, String> {
    let entries = |want_kind: AssetKind| -> Vec<PlistValue> {
        assets
            .iter()
            .filter(|a| a.kind == want_kind)
            .map(|asset| {
                let prefix = if want_kind == AssetKind::Color {
                    "ACColorName"
                } else {
                    "ACImageName"
                };
                let mut dict = Dictionary::new();
                dict.insert(
                    "catalogPath".to_owned(),
                    PlistValue::String(asset.catalog_path.to_string_lossy().into_owned()),
                );
                dict.insert(
                    "objcSymbol".to_owned(),
                    PlistValue::String(format!("{prefix}{}", objc_asset_identifier(&asset.name))),
                );
                dict.insert(
                    "relativePath".to_owned(),
                    PlistValue::String(asset.relative_path.clone()),
                );
                dict.insert(
                    "swiftSymbol".to_owned(),
                    PlistValue::String(swift_asset_identifier(&asset.name, false)),
                );
                PlistValue::Dictionary(dict)
            })
            .collect()
    };
    let mut root = Dictionary::new();
    root.insert(
        "colors".to_owned(),
        PlistValue::Array(entries(AssetKind::Color)),
    );
    root.insert(
        "images".to_owned(),
        PlistValue::Array(entries(AssetKind::Image)),
    );
    root.insert("symbols".to_owned(), PlistValue::Array(Vec::new()));
    let mut bytes = Vec::new();
    PlistValue::Dictionary(root)
        .to_writer_xml(&mut bytes)
        .map_err(|err| format!("failed serializing asset symbol index plist: {err}"))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_safe_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed creating {}: {err}", parent.display()))?;
    }
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!("refusing symlink output path {}", path.display()));
    }
    fs::write(path, bytes).map_err(|err| format!("failed writing {}: {err}", path.display()))
}

fn generate_asset_symbols(
    parsed: &ActoolArgs,
    assets: &[CatalogAsset],
) -> Result<Vec<PathBuf>, String> {
    let mut written = Vec::new();
    if let Some(raw_path) = parsed.last("--generate-asset-symbol-index") {
        let path = PathBuf::from(raw_path);
        let bytes = build_symbol_index_plist(assets)?;
        write_safe_bytes(&path, &bytes)?;
        written.push(path);
    }
    if let Some(raw_path) = parsed.last("--generate-objc-asset-symbols") {
        let path = PathBuf::from(raw_path);
        let bundle_id = parsed.last("--bundle-identifier").unwrap_or("");
        let hdr = render_objc_symbol_header(assets, bundle_id);
        write_safe_bytes(&path, hdr.as_bytes())?;
        written.push(path);
    }
    if let Some(raw_path) = parsed.last("--generate-swift-asset-symbols") {
        let path = PathBuf::from(raw_path);
        let swift = render_swift_symbol_extension(assets);
        write_safe_bytes(&path, swift.as_bytes())?;
        written.push(path);
    }
    written.sort();
    Ok(written)
}

fn safe_single_filename(raw: &str) -> Option<&str> {
    if raw.is_empty() || raw.contains('/') || raw.contains('\\') || raw == "." || raw == ".." {
        return None;
    }
    let mut comps = Path::new(raw).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Some(raw),
        _ => None,
    }
}

fn sanitize_asset_rel_path(name: &str) -> Result<PathBuf, String> {
    let mut rel = PathBuf::new();
    for segment in name.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains('\\') {
            return Err(format!("unsafe asset name '{name}'"));
        }
        rel.push(segment);
    }
    if rel.as_os_str().is_empty() {
        return Err("empty asset name".to_owned());
    }
    Ok(rel)
}

fn read_bounded_asset_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let file =
        File::open(path).map_err(|err| format!("failed opening {}: {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("failed stating {}: {err}", path.display()))?;
    if meta.len() > ASSET_FILE_BYTES_MAX {
        return Err(format!(
            "asset {} exceeds {ASSET_FILE_BYTES_MAX} bytes",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(ASSET_FILE_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed reading {}: {err}", path.display()))?;
    if bytes.len() as u64 > ASSET_FILE_BYTES_MAX {
        return Err(format!(
            "asset {} exceeds {ASSET_FILE_BYTES_MAX} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

fn scale_suffix(scale: u8) -> &'static str {
    match scale {
        2 => "@2x",
        3 => "@3x",
        _ => "",
    }
}

fn parse_scale(item: &JsonValue) -> Option<u8> {
    item.get("scale")
        .and_then(JsonValue::as_str)
        .map(|s| match s {
            "2x" => 2u8,
            "3x" => 3u8,
            _ => 1u8,
        })
}

fn parse_car_appearance(item: &JsonValue) -> CarAppearance {
    let Some(apps) = item.get("appearances").and_then(JsonValue::as_array) else {
        return CarAppearance::Any;
    };
    for entry in apps {
        if entry.get("appearance").and_then(JsonValue::as_str) == Some("luminosity") {
            match entry.get("value").and_then(JsonValue::as_str) {
                Some("dark") => return CarAppearance::Dark,
                Some("light") => return CarAppearance::Light,
                Some("tinted") => return CarAppearance::Tinted,
                _ => {}
            }
        }
    }
    CarAppearance::Any
}

fn parse_car_idiom(raw: Option<&str>) -> CarIdiom {
    match raw.unwrap_or("universal").to_ascii_lowercase().as_str() {
        "iphone" => CarIdiom::Phone,
        "ipad" => CarIdiom::Pad,
        "tv" => CarIdiom::Tv,
        "car" => CarIdiom::Car,
        "watch" => CarIdiom::Watch,
        "ios-marketing" | "marketing" => CarIdiom::Marketing,
        "mac" => CarIdiom::Mac,
        "vision" => CarIdiom::Vision,
        _ => CarIdiom::Universal,
    }
}

fn parse_car_color_space(raw: Option<&str>) -> CarColorSpace {
    match raw.unwrap_or("srgb") {
        "display-p3" => CarColorSpace::DisplayP3,
        "extended-srgb" => CarColorSpace::ExtendedSrgb,
        "extended-linear-srgb" => CarColorSpace::ExtendedLinearSrgb,
        "gray-gamma-22" => CarColorSpace::GrayGamma22,
        "extended-gray" => CarColorSpace::ExtendedGray,
        _ => CarColorSpace::Srgb,
    }
}

fn parse_color_component(val: &JsonValue) -> Option<f64> {
    if let Some(n) = val.as_f64() {
        if n > 1.0 && n <= 255.0 {
            return Some(n / 255.0);
        }
        return Some(n);
    }
    let s = val.as_str()?.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        let byte = u8::from_str_radix(hex, 16).ok()?;
        return Some(f64::from(byte) / 255.0);
    }
    if !s.contains('.')
        && !s.contains('e')
        && !s.contains('E')
        && let Ok(int_val) = s.parse::<u16>()
        && int_val > 1
        && int_val <= 255
    {
        return Some(f64::from(int_val) / 255.0);
    }
    s.parse::<f64>().ok()
}

fn collect_colorset_car_asset(asset: &CatalogAsset) -> Option<CarAsset> {
    let contents = read_json_bounded(&asset.dir.join("Contents.json"))?;
    let colors = contents.get("colors").and_then(JsonValue::as_array)?;
    let mut renditions = Vec::new();
    for entry in colors {
        let Some(color_obj) = entry.get("color").and_then(JsonValue::as_object) else {
            continue;
        };
        let appearance = parse_car_appearance(entry);
        let idiom = parse_car_idiom(entry.get("idiom").and_then(JsonValue::as_str));
        let mut color_space =
            parse_car_color_space(color_obj.get("color-space").and_then(JsonValue::as_str));
        let system_reference = color_obj
            .get("reference")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let comps = color_obj.get("components").and_then(JsonValue::as_object);
        let components = if let Some(map) = comps {
            if let Some(white) = map.get("white").and_then(parse_color_component) {
                if matches!(color_space, CarColorSpace::Srgb) {
                    color_space = CarColorSpace::GrayGamma22;
                }
                let alpha = map
                    .get("alpha")
                    .and_then(parse_color_component)
                    .unwrap_or(1.0);
                vec![white, alpha]
            } else {
                let r = map
                    .get("red")
                    .and_then(parse_color_component)
                    .unwrap_or(0.0);
                let g = map
                    .get("green")
                    .and_then(parse_color_component)
                    .unwrap_or(0.0);
                let b = map
                    .get("blue")
                    .and_then(parse_color_component)
                    .unwrap_or(0.0);
                let a = map
                    .get("alpha")
                    .and_then(parse_color_component)
                    .unwrap_or(1.0);
                vec![r, g, b, a]
            }
        } else if system_reference.is_some() {
            let val = if appearance == CarAppearance::Dark {
                1.0
            } else {
                0.0
            };
            vec![val, 1.0]
        } else {
            vec![0.0, 0.0, 0.0, 1.0]
        };
        renditions.push(CarColorRendition {
            appearance,
            idiom,
            color_space,
            components,
            system_reference,
        });
    }
    (!renditions.is_empty()).then(|| CarAsset::Color {
        name: asset.name.clone(),
        renditions,
    })
}

struct ImageStageCtx<'a> {
    asset: &'a CatalogAsset,
    intent: u32,
    preserve_pdf: bool,
    output_dir: &'a Path,
    has_rasterizer: bool,
    staged: &'a mut BTreeSet<String>,
    outputs: &'a mut Vec<PathBuf>,
    car_renditions: &'a mut Vec<CarImageRendition>,
    vector_jobs: &'a mut Vec<VectorJob>,
    asset_index: usize,
}

/// One vector image to convert at one scale after all other assets are staged.
struct VectorJob {
    src: PathBuf,
    dst: PathBuf,
    scale: u8,
    /// Whether `dst` is a build output, and not only a step on the way to `Assets.car`.
    keeps_file: bool,
    /// Where `dst` belongs in the outputs, counting only outputs that are not vector images.
    output_index: usize,
    /// The image in the list of car assets that this rendition belongs to.
    asset_index: usize,
    /// Where the rendition belongs in that image, counting only its bitmaps.
    rendition_index: usize,
    rendition_name: String,
    appearance: CarAppearance,
    idiom: CarIdiom,
    flags: u32,
}

/// Stages the bitmaps of one imageset and queues its vector images in `vector_jobs`.
///
/// The returned image has no renditions yet if all of them are still queued.
fn collect_imageset_and_stage(
    asset: &CatalogAsset,
    output_dir: &Path,
    has_rasterizer: bool,
    asset_index: usize,
    staged: &mut BTreeSet<String>,
    outputs: &mut Vec<PathBuf>,
    vector_jobs: &mut Vec<VectorJob>,
) -> Result<Option<CarAsset>, String> {
    let Some(contents) = read_json_bounded(&asset.dir.join("Contents.json")) else {
        return Ok(None);
    };
    let Some(images) = contents.get("images").and_then(JsonValue::as_array) else {
        return Ok(None);
    };
    let properties = contents.get("properties").unwrap_or(&JsonValue::Null);
    let intent = match properties
        .get("template-rendering-intent")
        .and_then(JsonValue::as_str)
    {
        Some("template") => CSI_FLAG_TEMPLATE,
        Some("original") => 0,
        _ => CSI_FLAG_AUTOMATIC,
    };
    let preserve_pdf = properties
        .get("preserves-vector-representation")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let mut car_renditions = Vec::new();
    let queued_before = vector_jobs.len();
    let mut ctx = ImageStageCtx {
        asset,
        intent,
        preserve_pdf,
        output_dir,
        has_rasterizer,
        staged,
        outputs,
        car_renditions: &mut car_renditions,
        vector_jobs,
        asset_index,
    };
    for item in images {
        stage_imageset_entry(&mut ctx, item)?;
    }
    let is_used = !car_renditions.is_empty() || vector_jobs.len() > queued_before;
    Ok(is_used.then(|| CarAsset::Image {
        name: asset.name.clone(),
        renditions: car_renditions,
    }))
}

fn stage_imageset_entry(ctx: &mut ImageStageCtx<'_>, item: &JsonValue) -> Result<(), String> {
    let Some(filename) = item.get("filename").and_then(JsonValue::as_str) else {
        return Ok(());
    };
    let Some(safe_name) = safe_single_filename(filename) else {
        return Ok(());
    };
    let src_path = ctx.asset.dir.join(safe_name);
    if !src_path.is_file() {
        return Ok(());
    }
    let rel_base = sanitize_asset_rel_path(&ctx.asset.name)?;
    let ext_lower = Path::new(safe_name)
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);
    match ext_lower.as_str() {
        "png" | "jpg" | "jpeg" => {
            stage_bitmap_entry(ctx, item, safe_name, &src_path, &rel_base, &ext_lower)
        }
        "svg" | "pdf" => stage_vector_entry(
            ctx,
            item,
            safe_name,
            &src_path,
            &rel_base,
            ext_lower == "pdf",
        ),
        _ => Ok(()),
    }
}

fn stage_bitmap_entry(
    ctx: &mut ImageStageCtx<'_>,
    item: &JsonValue,
    safe_name: &str,
    src_path: &Path,
    rel_base: &Path,
    ext_lower: &str,
) -> Result<(), String> {
    let scale = parse_scale(item).unwrap_or(1);
    let bytes = read_bounded_asset_bytes(src_path)?;
    let suffix = scale_suffix(scale);
    let rel_str = format!("{}{suffix}.{ext_lower}", rel_base.display());
    if ctx.staged.insert(rel_str.clone()) {
        let dst = ctx.output_dir.join(&rel_str);
        write_safe_bytes(&dst, &bytes)?;
        ctx.outputs.push(dst);
    }
    let appearance = parse_car_appearance(item);
    let idiom = parse_car_idiom(item.get("idiom").and_then(JsonValue::as_str));
    let scale = u16::from(scale);
    if ext_lower == "png" {
        if let Ok(image) = decode_png(&bytes) {
            ctx.car_renditions.push(CarImageRendition {
                appearance,
                idiom,
                scale,
                content: CarImageContent::Bitmap {
                    name: safe_name.to_owned(),
                    flags: ctx.intent,
                    image,
                },
            });
        }
    } else if let Ok(csi) = jpeg::prepare(&bytes, safe_name, scale, ctx.intent) {
        ctx.car_renditions.push(CarImageRendition::source(
            appearance, idiom, scale, false, csi,
        ));
    }
    Ok(())
}

fn stage_vector_entry(
    ctx: &mut ImageStageCtx<'_>,
    item: &JsonValue,
    filename: &str,
    src_path: &Path,
    rel_base: &Path,
    is_pdf: bool,
) -> Result<(), String> {
    let appearance = parse_car_appearance(item);
    let idiom = parse_car_idiom(item.get("idiom").and_then(JsonValue::as_str));
    let bytes = read_bounded_asset_bytes(src_path)?;
    let mut flags = CSI_FLAG_FROM_VECTOR | ctx.intent;
    // Untagged PDFs use scale zero on the image part. SVG and explicitly
    // preserved PDFs have a separate vector key alongside the 1x bitmap.
    if let Ok(csi) = vector::prepare(&bytes, is_pdf, filename) {
        let preserved = !is_pdf || ctx.preserve_pdf;
        if preserved {
            flags |= CSI_FLAG_PRESERVED;
        }
        ctx.car_renditions.push(CarImageRendition::source(
            appearance,
            idiom,
            u16::from(preserved),
            preserved,
            csi,
        ));
    }
    if !ctx.has_rasterizer {
        return Ok(());
    }
    let scales: Vec<u8> = parse_scale(item).map_or_else(|| vec![1, 2, 3], |s| vec![s]);
    for scale in scales {
        let suffix = scale_suffix(scale);
        let rel_png = format!("{}{suffix}.png", rel_base.display());
        let (dst, keeps_file) = reserve_vector_output(ctx, rel_png)?;
        ctx.vector_jobs.push(VectorJob {
            src: src_path.to_path_buf(),
            dst,
            scale,
            keeps_file,
            output_index: ctx.outputs.len(),
            asset_index: ctx.asset_index,
            rendition_index: ctx.car_renditions.len(),
            rendition_name: format!("{}{suffix}.png", ctx.asset.name),
            appearance,
            idiom,
            flags,
        });
    }
    Ok(())
}

/// Returns the path one conversion writes, and whether that file is kept.
///
/// Loose PNG files cannot express variants, so only the first entry keeps its file. Later entries
/// (such as a dark variant) are needed only inside `Assets.car`. Every path is different, because
/// conversions run at the same time.
fn reserve_vector_output(
    ctx: &mut ImageStageCtx<'_>,
    rel_png: String,
) -> Result<(PathBuf, bool), String> {
    let keeps_file = ctx.staged.insert(rel_png.clone());
    let dst = ctx.output_dir.join(if keeps_file {
        rel_png
    } else {
        format!("{rel_png}.variant{}.png", ctx.vector_jobs.len())
    });
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed creating {}: {err}", parent.display()))?;
    }
    if fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("refusing symlink output path {}", dst.display()));
    }
    Ok((dst, keeps_file))
}

/// Converts one queued image. Returns whether its file was written, and the decoded pixels.
fn convert_vector(job: &VectorJob, raster: VectorRasterizer<'_>) -> (bool, Option<RgbaImage>) {
    let is_written = raster(&job.src, &job.dst, job.scale)
        && fs::symlink_metadata(&job.dst).is_ok_and(|m| m.is_file() && m.len() > 0);
    let image = if is_written {
        read_bounded_asset_bytes(&job.dst)
            .and_then(|bytes| decode_png(&bytes))
            .ok()
    } else {
        None
    };
    if !job.keeps_file {
        drop(fs::remove_file(&job.dst));
    }
    (is_written, image)
}

/// Converts all queued vector images and puts the results where the catalog order wants them.
fn convert_vectors(
    jobs: Vec<VectorJob>,
    raster: VectorRasterizer<'_>,
    car_assets: &mut Vec<CarAsset>,
    outputs: &mut Vec<PathBuf>,
) {
    let converted = convert_ordered(&jobs, vector_workers(), |job| convert_vector(job, raster));
    // Going backwards, an insertion never moves a position that is still to be used.
    for (job, (is_written, image)) in jobs.into_iter().zip(converted).rev() {
        if is_written && job.keeps_file {
            outputs.insert(job.output_index, job.dst);
        }
        if let Some(image) = image
            && let Some(CarAsset::Image { renditions, .. }) = car_assets.get_mut(job.asset_index)
        {
            renditions.insert(
                job.rendition_index,
                CarImageRendition {
                    appearance: job.appearance,
                    idiom: job.idiom,
                    scale: u16::from(job.scale),
                    content: CarImageContent::Bitmap {
                        name: job.rendition_name,
                        flags: job.flags,
                        image,
                    },
                },
            );
        }
    }
    car_assets.retain(
        |asset| !matches!(asset, CarAsset::Image { renditions, .. } if renditions.is_empty()),
    );
}

#[derive(Debug, Default)]
struct AppIconState {
    primary_name: Option<String>,
    alternate_names: BTreeSet<String>,
    target_devices: Vec<String>,
}

fn parse_point_size(raw: Option<&str>) -> Option<(u32, u32)> {
    let (w_str, h_str) = raw?.split_once('x')?;
    let w = w_str.trim().parse::<f64>().ok()?;
    let h = h_str.trim().parse::<f64>().ok()?;
    if w <= 0.0 || h <= 0.0 || !w.is_finite() || !h.is_finite() {
        return None;
    }
    let to_u32 = |v: f64| -> Option<u32> {
        let rounded = format!("{v:.0}");
        rounded.parse::<u32>().ok().filter(|&n| n > 0)
    };
    Some((to_u32(w)?, to_u32(h)?))
}

fn is_single_size_appicon(images: &[JsonValue]) -> bool {
    !images.is_empty()
        && images.iter().all(|item| {
            item.get("idiom").and_then(JsonValue::as_str) == Some("universal")
                && item.get("scale").is_none()
                && item.get("size").and_then(JsonValue::as_str) == Some("1024x1024")
        })
        && images
            .iter()
            .any(|item| item.get("filename").and_then(JsonValue::as_str).is_some())
}

fn emit_loose_single_size_icons(
    icon_name: &str,
    base_image: &RgbaImage,
    output_dir: &Path,
    outputs: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let rel_base = sanitize_asset_rel_path(icon_name)?;
    for (side, suffix) in [(120u32, "60x60@2x.png"), (152u32, "76x76@2x~ipad.png")] {
        let down = downsample_rgba(base_image, side, side)?;
        let png_bytes = encode_png(&down)?;
        let dst = output_dir.join(format!("{}{suffix}", rel_base.display()));
        write_safe_bytes(&dst, &png_bytes)?;
        outputs.push(dst);
    }
    Ok(())
}

fn collect_appicon_asset(
    asset: &CatalogAsset,
    parsed: &ActoolArgs,
    target_devices: &[String],
    output_dir: &Path,
    outputs: &mut Vec<PathBuf>,
    state: &mut AppIconState,
) -> Result<Option<CarAsset>, String> {
    let primary = parsed.last("--app-icon");
    let alternates: BTreeSet<&str> = parsed
        .all("--alternate-app-icon")
        .iter()
        .map(String::as_str)
        .collect();
    let include_all = parsed.has("--include-all-app-icons");
    let is_primary = primary == Some(asset.name.as_str());
    let is_selected = is_primary || include_all || alternates.contains(asset.name.as_str());
    if !is_selected {
        return Ok(None);
    }
    let Some(contents) = read_json_bounded(&asset.dir.join("Contents.json")) else {
        return Ok(None);
    };
    let Some(images) = contents.get("images").and_then(JsonValue::as_array) else {
        return Ok(None);
    };
    let entries = if is_single_size_appicon(images) {
        collect_single_size_entries(
            asset,
            images,
            target_devices,
            is_primary && parsed.last("--standalone-icon-behavior") != Some("none"),
            output_dir,
            outputs,
        )?
    } else {
        collect_classic_appicon_entries(asset, images)
    };
    if entries.is_empty() {
        return Ok(None);
    }
    if is_primary {
        state.primary_name = Some(asset.name.clone());
    } else {
        state.alternate_names.insert(asset.name.clone());
    }
    Ok(Some(CarAsset::AppIcon {
        name: asset.name.clone(),
        entries,
    }))
}

fn collect_single_size_entries(
    asset: &CatalogAsset,
    images: &[JsonValue],
    target_devices: &[String],
    emit_loose: bool,
    output_dir: &Path,
    outputs: &mut Vec<PathBuf>,
) -> Result<Vec<CarAppIconEntry>, String> {
    let mut entries = Vec::new();
    let mut loose_written = false;
    for item in images {
        let Some(filename) = item.get("filename").and_then(JsonValue::as_str) else {
            continue;
        };
        let Some(safe_name) = safe_single_filename(filename) else {
            continue;
        };
        let src_path = asset.dir.join(safe_name);
        let Ok(bytes) = read_bounded_asset_bytes(&src_path) else {
            continue;
        };
        let Ok(image) = decode_png(&bytes) else {
            continue;
        };
        let appearance = parse_car_appearance(item);
        if emit_loose && !loose_written && appearance == CarAppearance::Any {
            emit_loose_single_size_icons(&asset.name, &image, output_dir, outputs)?;
            loose_written = true;
        }
        for dev in target_devices {
            entries.push(CarAppIconEntry {
                rendition_name: safe_name.to_owned(),
                appearance,
                idiom: parse_car_idiom(Some(dev.as_str())),
                scale: 1,
                point_width: 1024,
                point_height: 1024,
                image: image.clone(),
            });
        }
    }
    Ok(entries)
}

fn collect_classic_appicon_entries(
    asset: &CatalogAsset,
    images: &[JsonValue],
) -> Vec<CarAppIconEntry> {
    let mut entries = Vec::new();
    for item in images {
        let Some(filename) = item.get("filename").and_then(JsonValue::as_str) else {
            continue;
        };
        let Some(safe_name) = safe_single_filename(filename) else {
            continue;
        };
        let Some((point_width, point_height)) =
            parse_point_size(item.get("size").and_then(JsonValue::as_str))
        else {
            continue;
        };
        let src_path = asset.dir.join(safe_name);
        let Ok(bytes) = read_bounded_asset_bytes(&src_path) else {
            continue;
        };
        let Ok(image) = decode_png(&bytes) else {
            continue;
        };
        entries.push(CarAppIconEntry {
            rendition_name: safe_name.to_owned(),
            appearance: parse_car_appearance(item),
            idiom: parse_car_idiom(item.get("idiom").and_then(JsonValue::as_str)),
            scale: u16::from(parse_scale(item).unwrap_or(1)),
            point_width,
            point_height,
            image,
        });
    }
    entries
}

fn build_partial_info_plist(
    parsed: &ActoolArgs,
    assets: &[CatalogAsset],
    icon_state: &AppIconState,
) -> Dictionary {
    let mut dict = Dictionary::new();
    if let Some(primary) = &icon_state.primary_name {
        insert_bundle_icons(&mut dict, primary, icon_state);
    }
    for (flag, key) in [
        ("--accent-color", "NSAccentColorName"),
        ("--widget-background-color", "NSWidgetBackgroundColorName"),
    ] {
        if let Some(name) = parsed.last(flag)
            && assets
                .iter()
                .any(|a| a.kind == AssetKind::Color && a.has_defined_colors && a.name == name)
        {
            dict.insert(key.to_owned(), PlistValue::String(name.to_owned()));
        }
    }
    dict
}

fn insert_bundle_icons(dict: &mut Dictionary, primary: &str, state: &AppIconState) {
    let mut iphone_primary = Dictionary::new();
    iphone_primary.insert(
        "CFBundleIconFiles".to_owned(),
        PlistValue::Array(vec![PlistValue::String(format!("{primary}60x60"))]),
    );
    iphone_primary.insert(
        "CFBundleIconName".to_owned(),
        PlistValue::String(primary.to_owned()),
    );

    let mut ipad_primary = Dictionary::new();
    ipad_primary.insert(
        "CFBundleIconFiles".to_owned(),
        PlistValue::Array(vec![
            PlistValue::String(format!("{primary}60x60")),
            PlistValue::String(format!("{primary}76x76")),
        ]),
    );
    if state.target_devices.iter().any(|d| d == "ipad") {
        ipad_primary.insert(
            "CFBundleIconName".to_owned(),
            PlistValue::String(primary.to_owned()),
        );
    }

    let alternates = (!state.alternate_names.is_empty()).then(|| {
        let mut alt_map = Dictionary::new();
        for name in &state.alternate_names {
            let mut entry = Dictionary::new();
            entry.insert(
                "CFBundleIconName".to_owned(),
                PlistValue::String(name.clone()),
            );
            alt_map.insert(name.clone(), PlistValue::Dictionary(entry));
        }
        PlistValue::Dictionary(alt_map)
    });

    for (root_key, primary_dict) in [
        ("CFBundleIcons", iphone_primary),
        ("CFBundleIcons~ipad", ipad_primary),
    ] {
        let mut bundle_dict = Dictionary::new();
        bundle_dict.insert(
            "CFBundlePrimaryIcon".to_owned(),
            PlistValue::Dictionary(primary_dict),
        );
        if let Some(alt_val) = &alternates {
            bundle_dict.insert("CFBundleAlternateIcons".to_owned(), alt_val.clone());
        }
        dict.insert(root_key.to_owned(), PlistValue::Dictionary(bundle_dict));
    }
}

fn encode_ld64_depinfo(catalogs: &[PathBuf], outputs: &[PathBuf]) -> Vec<u8> {
    let mut deps = Vec::new();
    deps.push(0x00);
    deps.extend_from_slice(format!("actool-{ACTOOL_BUNDLE_VERSION}").as_bytes());
    deps.push(0x00);
    for input in catalogs {
        deps.push(0x10);
        deps.extend_from_slice(input.to_string_lossy().as_bytes());
        deps.push(0x00);
    }
    for output in outputs {
        deps.push(0x40);
        deps.extend_from_slice(output.to_string_lossy().as_bytes());
        deps.push(0x00);
    }
    deps
}

fn compile_catalogs(
    parsed: &ActoolArgs,
    resolved_catalogs: &[PathBuf],
    assets: &[CatalogAsset],
    output_dir: &Path,
    rasterize: Option<VectorRasterizer<'_>>,
) -> Result<Vec<PathBuf>, String> {
    let target_devices: Vec<String> = if parsed.all("--target-device").is_empty() {
        vec!["iphone".to_owned(), "ipad".to_owned()]
    } else {
        parsed.all("--target-device").to_vec()
    };
    let mut outputs = Vec::new();
    let mut staged = BTreeSet::new();
    let mut car_assets = Vec::new();
    let mut vector_jobs = Vec::new();
    let mut icon_state = AppIconState {
        target_devices: target_devices.clone(),
        ..AppIconState::default()
    };

    for asset in assets {
        match asset.kind {
            AssetKind::Color => {
                if let Some(car_color) = collect_colorset_car_asset(asset) {
                    car_assets.push(car_color);
                }
            }
            AssetKind::Image => {
                if let Some(car_img) = collect_imageset_and_stage(
                    asset,
                    output_dir,
                    rasterize.is_some(),
                    car_assets.len(),
                    &mut staged,
                    &mut outputs,
                    &mut vector_jobs,
                )? {
                    car_assets.push(car_img);
                }
            }
            AssetKind::AppIcon => {
                if let Some(car_icon) = collect_appicon_asset(
                    asset,
                    parsed,
                    &target_devices,
                    output_dir,
                    &mut outputs,
                    &mut icon_state,
                )? {
                    car_assets.push(car_icon);
                }
            }
        }
    }

    if let Some(raster) = rasterize {
        convert_vectors(vector_jobs, raster, &mut car_assets, &mut outputs);
    }

    let car_opts = CarCompileOptions {
        platform: parsed.last("--platform").unwrap_or("iphoneos").to_owned(),
        deployment_target: parsed
            .last("--minimum-deployment-target")
            .unwrap_or("17.0")
            .to_owned(),
    };
    let compiled = compile_car(&car_assets, &car_opts)?;
    if compiled.rendition_count > 0 {
        let car_path = output_dir.join("Assets.car");
        write_safe_bytes(&car_path, &compiled.bytes)?;
        outputs.insert(0, car_path);
    }

    write_partial_plist_and_depinfo(parsed, resolved_catalogs, assets, &icon_state, &mut outputs)?;
    Ok(outputs)
}

fn write_partial_plist_and_depinfo(
    parsed: &ActoolArgs,
    resolved_catalogs: &[PathBuf],
    assets: &[CatalogAsset],
    icon_state: &AppIconState,
    outputs: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if let Some(raw_plist_path) = parsed.last("--output-partial-info-plist") {
        let plist_path = PathBuf::from(raw_plist_path);
        let partial = build_partial_info_plist(parsed, assets, icon_state);
        let mut bytes = Vec::new();
        PlistValue::Dictionary(partial)
            .to_writer_xml(&mut bytes)
            .map_err(|err| format!("failed serializing partial Info.plist: {err}"))?;
        bytes.push(b'\n');
        write_safe_bytes(&plist_path, &bytes)?;
        outputs.push(plist_path);
    }

    if let Some(raw_dep_path) = parsed.last("--export-dependency-info") {
        let dep_path = PathBuf::from(raw_dep_path);
        let deps = encode_ld64_depinfo(resolved_catalogs, outputs);
        write_safe_bytes(&dep_path, &deps)?;
    }

    Ok(())
}

fn emit_compilation_results(outputs: &[PathBuf], stdout: &mut dyn Write) -> Result<(), String> {
    writeln!(stdout, "/* com.apple.actool.compilation-results */")
        .map_err(|err| format!("failed writing compilation results: {err}"))?;
    for path in outputs {
        writeln!(stdout, "{}", path.display())
            .map_err(|err| format!("failed writing compilation results: {err}"))?;
    }
    writeln!(stdout)
        .and_then(|()| stdout.flush())
        .map_err(|err| format!("failed flushing compilation results: {err}"))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn emits_xml_and_binary_version_plists() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let xml_code = run_actool(
            &[
                "--version".to_owned(),
                "--output-format".to_owned(),
                "xml1".to_owned(),
            ],
            None,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(xml_code, 0);
        assert_eq!(stderr, [] as [u8; 0]);
        let xml_val = PlistValue::from_reader(Cursor::new(&stdout)).unwrap();
        let info = xml_val.as_dictionary().unwrap()["com.apple.actool.version"]
            .as_dictionary()
            .unwrap();
        assert_eq!(info["bundle-version"].as_string(), Some("25098"));
        assert_eq!(info["short-bundle-version"].as_string(), Some("27.0"));

        stdout.clear();
        let bin_code = run_actool(
            &[
                "--version".to_owned(),
                "--output-format".to_owned(),
                "binary1".to_owned(),
            ],
            None,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(bin_code, 0);
        assert!(stdout.starts_with(b"bplist00"));
        let bin_val = PlistValue::from_reader(Cursor::new(&stdout)).unwrap();
        assert_eq!(
            bin_val.as_dictionary().unwrap()["com.apple.actool.version"]
                .as_dictionary()
                .unwrap()["short-bundle-version"]
                .as_string(),
            Some("27.0")
        );
    }

    #[test]
    fn generates_swift_objc_and_index_symbols_with_namespaces() {
        let dir = TempDir::new().unwrap();
        let xcassets = dir.path().join("Assets.xcassets");
        let ns_dir = xcassets.join("Icons");
        fs::create_dir_all(ns_dir.join("2x-Arrow.imageset")).unwrap();
        fs::write(
            ns_dir.join("Contents.json"),
            r#"{"properties":{"provides-namespace":true}}"#,
        )
        .unwrap();
        fs::create_dir_all(xcassets.join("default.colorset")).unwrap();
        fs::create_dir_all(xcassets.join("brand-blue.colorset")).unwrap();

        let out_dir = dir.path().join("out");
        let swift_out = out_dir.join("GeneratedAssetSymbols.swift");
        let objc_out = out_dir.join("GeneratedAssetSymbols.h");
        let idx_out = out_dir.join("GeneratedAssetSymbols-Index.plist");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_actool(
            &[
                "--compile".to_owned(),
                out_dir.to_string_lossy().into_owned(),
                "--bundle-identifier".to_owned(),
                "dev.stackflip.test".to_owned(),
                "--generate-swift-asset-symbols".to_owned(),
                swift_out.to_string_lossy().into_owned(),
                "--generate-objc-asset-symbols".to_owned(),
                objc_out.to_string_lossy().into_owned(),
                "--generate-asset-symbol-index".to_owned(),
                idx_out.to_string_lossy().into_owned(),
                xcassets.to_string_lossy().into_owned(),
            ],
            None,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, 0);
        let out_txt = String::from_utf8(stdout.clone()).unwrap();
        assert!(out_txt.contains("/* com.apple.actool.compilation-results */"));
        assert!(out_txt.contains("GeneratedAssetSymbols.swift"));

        let swift_src = fs::read_to_string(&swift_out).unwrap();
        assert!(swift_src.contains(
            "static let brandBlue = DeveloperToolsSupport.ColorResource(name: \"brand-blue\""
        ));
        assert!(swift_src.contains(
            "static let `default` = DeveloperToolsSupport.ColorResource(name: \"default\""
        ));
        assert!(swift_src.contains(
            "static let icons2xArrow = DeveloperToolsSupport.ImageResource(name: \"Icons/2x-Arrow\""
        ));

        let objc_src = fs::read_to_string(&objc_out).unwrap();
        assert!(objc_src.contains("ACBundleID AC_SWIFT_PRIVATE = @\"dev.stackflip.test\""));
        assert!(objc_src.contains("ACColorNameBrandBlue AC_SWIFT_PRIVATE = @\"brand-blue\""));
        assert!(
            objc_src.contains("ACImageNameIcons2xArrow AC_SWIFT_PRIVATE = @\"Icons/2x-Arrow\"")
        );

        let idx = PlistValue::from_file(&idx_out).unwrap();
        assert_eq!(
            idx.as_dictionary().unwrap()["colors"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            idx.as_dictionary().unwrap()["images"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    fn write_sample_compile_catalog(xcassets: &Path) {
        for (rel, body) in [
            ("Logo.imageset/logo@2x.png", b"PNG2X".as_slice()),
            (
                "Logo.imageset/Contents.json",
                br#"{"images":[{"idiom":"universal","filename":"logo@2x.png","scale":"2x"}]}"#,
            ),
            ("Vec.imageset/vec.svg", b"<svg/>"),
            (
                "Vec.imageset/Contents.json",
                br#"{"images":[{"idiom":"universal","filename":"vec.svg"}]}"#,
            ),
            (
                "AccentColor.colorset/Contents.json",
                br#"{"colors":[{"color":{"color-space":"srgb"},"idiom":"universal"}]}"#,
            ),
            (
                "EmptyColor.colorset/Contents.json",
                br#"{"colors":[{"idiom":"universal"}]}"#,
            ),
        ] {
            let p = xcassets.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
    }

    #[test]
    fn compiles_bitmaps_vectors_partial_plist_and_ld64_depinfo() {
        let dir = TempDir::new().unwrap();
        let xcassets = dir.path().join("Assets.xcassets");
        write_sample_compile_catalog(&xcassets);
        let out_dir = dir.path().join("compiled");
        let partial_path = dir.path().join("partial.plist");
        let dep_path = dir.path().join("actool.d");
        let rasterizer = |_src: &Path, dst: &Path, scale: u8| -> bool {
            fs::write(dst, format!("raster-{scale}")).is_ok()
        };

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let args: Vec<String> = [
            "--compile",
            out_dir.to_str().unwrap(),
            "--accent-color",
            "AccentColor",
            "--widget-background-color",
            "EmptyColor",
            "--output-partial-info-plist",
            partial_path.to_str().unwrap(),
            "--export-dependency-info",
            dep_path.to_str().unwrap(),
            xcassets.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(
            run_actool(&args, Some(&rasterizer), &mut stdout, &mut stderr),
            0
        );
        assert_eq!(fs::read(out_dir.join("Logo@2x.png")).unwrap(), b"PNG2X");
        assert_eq!(fs::read(out_dir.join("Vec.png")).unwrap(), b"raster-1");
        assert_eq!(fs::read(out_dir.join("Vec@2x.png")).unwrap(), b"raster-2");
        assert_eq!(fs::read(out_dir.join("Vec@3x.png")).unwrap(), b"raster-3");

        let partial = PlistValue::from_file(&partial_path).unwrap();
        let dict = partial.as_dictionary().unwrap();
        assert_eq!(dict["NSAccentColorName"].as_string(), Some("AccentColor"));
        assert!(dict.get("NSWidgetBackgroundColorName").is_none());

        let dep_bytes = fs::read(&dep_path).unwrap();
        assert!(dep_bytes.starts_with(b"\x00actool-25098\x00"));
        assert!(
            dep_bytes
                .windows(12)
                .any(|w| w == b"partial.plist".get(..12).unwrap())
        );
        let stdout_txt = String::from_utf8(stdout).unwrap();
        assert!(stdout_txt.contains("/* com.apple.actool.compilation-results */"));
        let car_bytes = fs::read(out_dir.join("Assets.car")).unwrap();
        assert!(crate::car::validate_car_bytes(&car_bytes).is_ok());
    }

    fn make_png(w: u32, h: u32, rgba_pixel: [u8; 4]) -> Vec<u8> {
        let img = RgbaImage {
            width: w,
            height: h,
            rgba: rgba_pixel.repeat((w * h) as usize),
            color_space: crate::png_codec::ColorSpaceHint::Srgb,
        };
        encode_png(&img).unwrap()
    }

    fn write_rich_car_fixture(xcassets: &Path) {
        let img_1x = make_png(16, 16, [255, 20, 40, 255]);
        let img_2x_dark = make_png(32, 32, [20, 200, 255, 255]);
        let icon_1024 = make_png(256, 256, [10, 90, 220, 255]);
        let alt_1024 = make_png(256, 256, [220, 90, 10, 255]);
        let unselected_1024 = make_png(64, 64, [0, 0, 0, 255]);

        let files: [(&str, Vec<u8>); 12] = [
            ("Brand.colorset/Contents.json", br#"{"colors":[{"idiom":"universal","color":{"color-space":"srgb","components":{"red":"0x10","green":"0x80","blue":"0xFF","alpha":"1.0"}}},{"idiom":"universal","appearances":[{"appearance":"luminosity","value":"dark"}],"color":{"color-space":"display-p3","components":{"red":"0.2","green":"0.9","blue":"0.4","alpha":"1.0"}}}]}"#.to_vec()),
            ("LabelRef.colorset/Contents.json", br#"{"colors":[{"idiom":"universal","color":{"reference":"labelColor"}}]}"#.to_vec()),
            ("Badge.imageset/badge.png", img_1x),
            ("Badge.imageset/badge-dark@2x.png", img_2x_dark),
            ("Badge.imageset/Contents.json", br#"{"images":[{"idiom":"universal","filename":"badge.png","scale":"1x"},{"idiom":"universal","appearances":[{"appearance":"luminosity","value":"dark"}],"filename":"badge-dark@2x.png","scale":"2x"}],"properties":{"template-rendering-intent":"template"}}"#.to_vec()),
            ("AppIcon.appiconset/icon.png", icon_1024.clone()),
            ("AppIcon.appiconset/icon-dark.png", icon_1024),
            ("AppIcon.appiconset/Contents.json", br#"{"images":[{"idiom":"universal","platform":"ios","size":"1024x1024","filename":"icon.png"},{"idiom":"universal","platform":"ios","size":"1024x1024","appearances":[{"appearance":"luminosity","value":"dark"}],"filename":"icon-dark.png"}]}"#.to_vec()),
            ("AltIcon.appiconset/alt.png", alt_1024),
            ("AltIcon.appiconset/Contents.json", br#"{"images":[{"idiom":"universal","platform":"ios","size":"1024x1024","filename":"alt.png"}]}"#.to_vec()),
            ("UnusedIcon.appiconset/unused.png", unselected_1024),
            ("UnusedIcon.appiconset/Contents.json", br#"{"images":[{"idiom":"universal","platform":"ios","size":"1024x1024","filename":"unused.png"}]}"#.to_vec()),
        ];
        for (rel, body) in files {
            let p = xcassets.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
    }

    #[test]
    fn compiles_colors_images_and_single_size_appicon_into_assets_car() {
        let dir = TempDir::new().unwrap();
        let xcassets = dir.path().join("Assets.xcassets");
        write_rich_car_fixture(&xcassets);
        let out_dir = dir.path().join("out");
        let partial_path = dir.path().join("partial.plist");
        let dep_path = dir.path().join("actool.d");
        let args: Vec<String> = [
            "--compile",
            out_dir.to_str().unwrap(),
            "--app-icon",
            "AppIcon",
            "--alternate-app-icon",
            "AltIcon",
            "--target-device",
            "iphone",
            "--target-device",
            "ipad",
            "--accent-color",
            "Brand",
            "--output-partial-info-plist",
            partial_path.to_str().unwrap(),
            "--export-dependency-info",
            dep_path.to_str().unwrap(),
            xcassets.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        assert_eq!(run_actool(&args, None, &mut stdout, &mut stderr), 0);

        let car_bytes = fs::read(out_dir.join("Assets.car")).unwrap();
        let summary = crate::car::validate_car_bytes(&car_bytes).unwrap();
        // Brand(2) + LabelRef(1) + Badge(2) + AppIcon(2 MSIS + 4 bitmaps) + AltIcon(2 MSIS + 2 bitmaps) = 15
        assert_eq!(summary.renditions, 15);
        assert_eq!(summary.facets, 5);

        let loose_iphone =
            decode_png(&fs::read(out_dir.join("AppIcon60x60@2x.png")).unwrap()).unwrap();
        assert_eq!((loose_iphone.width, loose_iphone.height), (120, 120));
        let loose_ipad =
            decode_png(&fs::read(out_dir.join("AppIcon76x76@2x~ipad.png")).unwrap()).unwrap();
        assert_eq!((loose_ipad.width, loose_ipad.height), (152, 152));

        let partial = PlistValue::from_file(&partial_path).unwrap();
        let root = partial.as_dictionary().unwrap();
        assert_eq!(root["NSAccentColorName"].as_string(), Some("Brand"));
        let icons = root["CFBundleIcons"].as_dictionary().unwrap();
        assert_eq!(
            icons["CFBundlePrimaryIcon"].as_dictionary().unwrap()["CFBundleIconName"].as_string(),
            Some("AppIcon")
        );
        assert!(
            icons["CFBundleAlternateIcons"]
                .as_dictionary()
                .unwrap()
                .contains_key("AltIcon")
        );
        assert!(root.contains_key("CFBundleIcons~ipad"));
        let out_txt = String::from_utf8(stdout).unwrap();
        assert!(out_txt.contains("Assets.car"));
    }

    #[test]
    fn rasterizes_each_vector_variant_of_an_imageset_separately() {
        let dir = TempDir::new().unwrap();
        let set = dir.path().join("Assets.xcassets/Vec.imageset");
        fs::create_dir_all(&set).unwrap();
        fs::write(set.join("light.svg"), "<svg/>").unwrap();
        fs::write(set.join("dark.svg"), "<svg/>").unwrap();
        fs::write(
            set.join("Contents.json"),
            r#"{"images":[{"idiom":"universal","filename":"light.svg"},{"idiom":"universal","filename":"dark.svg","appearances":[{"appearance":"luminosity","value":"dark"}]}]}"#,
        )
        .unwrap();
        let light = make_png(4, 4, [255, 255, 255, 255]);
        let dark = make_png(4, 4, [0, 0, 0, 255]);
        let calls = std::sync::Mutex::new(Vec::new());
        let rasterizer = |src: &Path, dst: &Path, scale: u8| -> bool {
            let name = src.file_name().unwrap().to_str().unwrap().to_owned();
            let png = if name == "dark.svg" { &dark } else { &light };
            calls.lock().unwrap().push((name, scale));
            fs::write(dst, png).is_ok()
        };

        let out_dir = dir.path().join("out");
        let args: Vec<String> = [
            "--compile",
            out_dir.to_str().unwrap(),
            dir.path().join("Assets.xcassets").to_str().unwrap(),
        ]
        .map(str::to_owned)
        .to_vec();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let code = run_actool(&args, Some(&rasterizer), &mut stdout, &mut stderr);
        assert_eq!(code, 0);

        let mut calls = calls.into_inner().unwrap();
        calls.sort();
        let expected = ["dark.svg", "light.svg"]
            .into_iter()
            .flat_map(|name| [1, 2, 3].map(|scale| (name.to_owned(), scale)))
            .collect::<Vec<_>>();
        assert_eq!(calls, expected);
        let car = fs::read(out_dir.join("Assets.car")).unwrap();
        assert_eq!(crate::car::validate_car_bytes(&car).unwrap().renditions, 8);
        // The loose files are the light variant, and nothing of the dark one stays behind.
        let mut loose: Vec<_> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        loose.sort();
        assert_eq!(loose, ["Assets.car", "Vec.png", "Vec@2x.png", "Vec@3x.png"]);
        assert_eq!(fs::read(out_dir.join("Vec.png")).unwrap(), light);
    }

    /// Writes `<catalog>/<name>.imageset` with one image per `(filename, scale)`.
    fn write_mixed_imageset(catalog: &Path, name: &str, images: &[(&str, &str)]) {
        let set = catalog.join(format!("{name}.imageset"));
        fs::create_dir_all(&set).unwrap();
        let mut entries = Vec::new();
        for (filename, scale) in images {
            fs::write(set.join(filename), make_png(1, 1, [9, 9, 9, 255])).unwrap();
            entries.push(serde_json::json!({"filename": filename, "scale": scale}));
        }
        let contents = serde_json::json!({ "images": entries });
        fs::write(set.join("Contents.json"), contents.to_string()).unwrap();
    }

    #[test]
    fn converted_images_keep_their_place_among_bitmaps_and_failures() {
        let dir = TempDir::new().unwrap();
        let catalog = dir.path().join("Assets.xcassets");
        let out_dir = dir.path().join("out");
        write_mixed_imageset(
            &catalog,
            "A",
            &[
                ("a.svg", "1x"),
                ("bad.svg", "2x"),
                ("b.png", "3x"),
                ("c.svg", "3x"),
                ("d.svg", "2x"),
                ("e.png", "1x"),
            ],
        );
        write_mixed_imageset(&catalog, "B", &[("bad.svg", "1x")]);
        write_mixed_imageset(&catalog, "C", &[("f.png", "1x"), ("g.pdf", "2x")]);
        // The width tells which source a rendition came from.
        let raster = |src: &Path, dst: &Path, _scale: u8| -> bool {
            let width = match src.file_name().and_then(|name| name.to_str()) {
                Some("a.svg") => 11,
                Some("c.svg") => 13,
                Some("d.svg") => 14,
                Some("g.pdf") => 17,
                _ => return false,
            };
            fs::write(dst, make_png(width, 1, [9, 9, 9, 255])).is_ok()
        };

        let (mut staged, mut outputs) = (BTreeSet::new(), Vec::new());
        let (mut car_assets, mut jobs) = (Vec::new(), Vec::new());
        for asset in collect_catalog_assets(&[catalog]).unwrap() {
            let index = car_assets.len();
            car_assets.extend(
                collect_imageset_and_stage(
                    &asset,
                    &out_dir,
                    true,
                    index,
                    &mut staged,
                    &mut outputs,
                    &mut jobs,
                )
                .unwrap(),
            );
        }
        convert_vectors(jobs, &raster, &mut car_assets, &mut outputs);

        let found: Vec<(&str, Vec<u32>)> = car_assets
            .iter()
            .map(|asset| match asset {
                CarAsset::Image { name, renditions } => (
                    name.as_str(),
                    renditions
                        .iter()
                        .filter_map(|item| match &item.content {
                            CarImageContent::Bitmap { image, .. } => Some(image.width),
                            CarImageContent::Source(_) => None,
                        })
                        .collect(),
                ),
                other => panic!("unexpected asset {other:?}"),
            })
            .collect();
        assert_eq!(found, [("A", vec![11, 1, 13, 14, 1]), ("C", vec![1, 17])]);
        // `d.svg` is a second image at 2x and `e.png` a second one at 1x, so neither keeps a file.
        assert_eq!(
            outputs,
            ["A.png", "A@3x.png", "C.png", "C@2x.png"].map(|name| out_dir.join(name))
        );
        assert_eq!(fs::read_dir(&out_dir).unwrap().count(), outputs.len());
    }

    #[test]
    fn compile_converts_vector_images_at_the_same_time() {
        let dir = TempDir::new().unwrap();
        let catalog = dir.path().join("Assets.xcassets");
        for index in 0..8 {
            write_mixed_imageset(&catalog, &format!("Icon{index}"), &[("i.svg", "1x")]);
        }
        let expected = vector_workers().min(8);
        let started = std::sync::Mutex::new(Vec::new());
        let changed = std::sync::Condvar::new();
        // Every conversion waits until as many have started as may run at once.
        let raster = |src: &Path, dst: &Path, _: u8| -> bool {
            let mut sources = started.lock().unwrap();
            sources.push(src.to_path_buf());
            changed.notify_all();
            let limit = std::time::Duration::from_secs(20);
            let (_sources, waited) = changed
                .wait_timeout_while(sources, limit, |sources| sources.len() < expected)
                .unwrap();
            !waited.timed_out() && fs::write(dst, make_png(1, 1, [1, 2, 3, 255])).is_ok()
        };
        let out_dir = dir.path().join("out");
        let args = [
            "--compile",
            out_dir.to_str().unwrap(),
            catalog.to_str().unwrap(),
        ]
        .map(str::to_owned);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        assert_eq!(
            run_actool(&args, Some(&raster), &mut stdout, &mut stderr),
            0
        );
        let car = fs::read(out_dir.join("Assets.car")).unwrap();
        assert_eq!(crate::car::validate_car_bytes(&car).unwrap().renditions, 8);
    }

    #[test]
    fn empty_catalog_omits_assets_car() {
        let dir = TempDir::new().unwrap();
        let empty_cat = dir.path().join("Empty.xcassets");
        fs::create_dir_all(empty_cat.join("Placeholder.colorset")).unwrap();
        fs::write(
            empty_cat.join("Placeholder.colorset/Contents.json"),
            br#"{"colors":[{"idiom":"universal"}]}"#,
        )
        .unwrap();
        let empty_out = dir.path().join("empty_out");
        let empty_args: Vec<String> = [
            "--compile",
            empty_out.to_str().unwrap(),
            empty_cat.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        assert_eq!(run_actool(&empty_args, None, &mut stdout, &mut stderr), 0);
        assert!(!empty_out.join("Assets.car").exists());
    }
}
