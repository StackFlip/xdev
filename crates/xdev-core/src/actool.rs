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

/// Emulated `actool` bundle version reported via `--version`.
pub const ACTOOL_BUNDLE_VERSION: &str = "25098";

/// Emulated `actool` short version reported via `--version`.
pub const ACTOOL_SHORT_VERSION: &str = "27.0";

/// Optional callback invoked by `actool --compile` to rasterize `.svg` / `.pdf` vector assets
/// into PNGs at scale `1`, `2`, or `3`.
pub type VectorRasterizer<'a> = &'a dyn Fn(&Path, &Path, u8) -> bool;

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

    fn has(&self, flag: &str) -> bool {
        self.options.contains_key(flag)
    }
}

#[derive(Debug, Clone)]
struct CatalogAsset {
    name: String,
    relative_path: String,
    is_color: bool,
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
                is_color: true,
                has_defined_colors: colorset_has_defined_colors(&child),
                catalog_path: item.catalog_path.clone(),
                dir: child,
            }),
            Some("imageset") => found.push(CatalogAsset {
                name: format!("{}{base}", item.ns_prefix),
                relative_path: rel,
                is_color: false,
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

    for (is_color, kind, mark, what) in [
        (true, "ColorResource", "Color", "color"),
        (false, "ImageResource", "Image", "image"),
    ] {
        let group: Vec<&CatalogAsset> = assets.iter().filter(|a| a.is_color == is_color).collect();
        if group.is_empty() {
            continue;
        }
        lines.push(format!("// MARK: - {mark} Symbols -\n"));
        lines.push("@available(iOS 17.0, macOS 14.0, tvOS 17.0, watchOS 10.0, *)".to_owned());
        lines.push(format!("extension DeveloperToolsSupport.{kind} {{\n"));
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
                "    static let {sym} = DeveloperToolsSupport.{kind}(name: \"{}\", bundle: resourceBundle)\n",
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
        .filter(|a| a.is_color)
        .chain(assets.iter().filter(|a| !a.is_color))
    {
        let (what, prefix) = if asset.is_color {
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
    let entries = |want_color: bool| -> Vec<PlistValue> {
        assets
            .iter()
            .filter(|a| a.is_color == want_color)
            .map(|asset| {
                let prefix = if want_color {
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
    root.insert("colors".to_owned(), PlistValue::Array(entries(true)));
    root.insert("images".to_owned(), PlistValue::Array(entries(false)));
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
    Ok(bytes)
}

fn scale_suffix(scale: u8) -> &'static str {
    match scale {
        2 => "@2x",
        3 => "@3x",
        _ => "",
    }
}

fn stage_imageset_entry(
    asset: &CatalogAsset,
    item: &JsonValue,
    output_dir: &Path,
    rasterize: Option<VectorRasterizer<'_>>,
    staged: &mut BTreeSet<String>,
    outputs: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let Some(filename) = item.get("filename").and_then(JsonValue::as_str) else {
        return Ok(());
    };
    let Some(safe_name) = safe_single_filename(filename) else {
        return Ok(());
    };
    let src_path = asset.dir.join(safe_name);
    if !src_path.is_file() {
        return Ok(());
    }
    let rel_base = sanitize_asset_rel_path(&asset.name)?;
    let ext_lower = Path::new(safe_name)
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);
    let explicit_scale = item
        .get("scale")
        .and_then(JsonValue::as_str)
        .map(|s| match s {
            "2x" => 2u8,
            "3x" => 3u8,
            _ => 1u8,
        });

    match ext_lower.as_str() {
        "png" | "jpg" | "jpeg" => {
            let suffix = scale_suffix(explicit_scale.unwrap_or(1));
            let rel_str = format!("{}{suffix}.{ext_lower}", rel_base.display());
            if staged.insert(rel_str.clone()) {
                let dst = output_dir.join(&rel_str);
                let bytes = read_bounded_asset_bytes(&src_path)?;
                write_safe_bytes(&dst, &bytes)?;
                outputs.push(dst);
            }
        }
        "svg" | "pdf" => {
            let Some(raster) = rasterize else {
                return Ok(());
            };
            let scales: Vec<u8> = explicit_scale.map_or_else(|| vec![1, 2, 3], |s| vec![s]);
            for scale in scales {
                let suffix = scale_suffix(scale);
                let rel_str = format!("{}{suffix}.png", rel_base.display());
                if !staged.insert(rel_str.clone()) {
                    continue;
                }
                let dst = output_dir.join(&rel_str);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("failed creating {}: {err}", parent.display()))?;
                }
                if fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err(format!("refusing symlink output path {}", dst.display()));
                }
                if raster(&src_path, &dst, scale)
                    && fs::symlink_metadata(&dst).is_ok_and(|m| m.is_file() && m.len() > 0)
                {
                    outputs.push(dst);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn build_partial_info_plist(parsed: &ActoolArgs, assets: &[CatalogAsset]) -> Dictionary {
    let mut dict = Dictionary::new();
    for (flag, key) in [
        ("--accent-color", "NSAccentColorName"),
        ("--widget-background-color", "NSWidgetBackgroundColorName"),
    ] {
        if let Some(name) = parsed.last(flag)
            && assets
                .iter()
                .any(|a| a.is_color && a.has_defined_colors && a.name == name)
        {
            dict.insert(key.to_owned(), PlistValue::String(name.to_owned()));
        }
    }
    dict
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
    let mut outputs = Vec::new();
    let mut staged = BTreeSet::new();
    for asset in assets.iter().filter(|a| !a.is_color) {
        let Some(contents) = read_json_bounded(&asset.dir.join("Contents.json")) else {
            continue;
        };
        let Some(images) = contents.get("images").and_then(JsonValue::as_array) else {
            continue;
        };
        for item in images {
            stage_imageset_entry(
                asset,
                item,
                output_dir,
                rasterize,
                &mut staged,
                &mut outputs,
            )?;
        }
    }

    if let Some(raw_plist_path) = parsed.last("--output-partial-info-plist") {
        let plist_path = PathBuf::from(raw_plist_path);
        let partial = build_partial_info_plist(parsed, assets);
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
        let deps = encode_ld64_depinfo(resolved_catalogs, &outputs);
        write_safe_bytes(&dep_path, &deps)?;
    }

    Ok(outputs)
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
        let out_txt = String::from_utf8(stdout).unwrap();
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
    }
}
