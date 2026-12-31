//! Expo app resource staging strictly inside [`SafeOutputRoot`] (ADR-002).
//!
//! Stages `Info.plist` (with recursive Xcode `$(VAR)` expansion, `UIDeviceFamily`, and Linux
//! `UILaunchScreen`), `main.jsbundle`, `assets/`, `UIAppFonts`, `Expo.plist`,
//! `EXConstants.bundle`, `EXUpdates.bundle`, `RNSVGFilters.bundle`, `ip.txt`, and `iconPath`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PBX_RESOURCE_FILE_BYTES_MAX: u64 = 64 * 1024 * 1024;
const PBX_RESOURCES_STAGED_MAX: usize = 512;
const FONT_SEARCH_FILES_MAX: usize = 4_096;

use xdev_core::autolinking::RnAutolinkingManifest;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::plist_util::{
    build_bundle_info_plist, prepare_ios_info_plist_with_launch_storyboard,
    stamp_ios_sdk_info_plist,
};
use xdev_core::storyboard::compile_launch_storyboard_to_dir;

use crate::darwin_tools::run_actool_with_rasterizers;
use crate::expo_dev_launcher_autoconnect::{
    AUTOCONNECT_DIGEST_PLIST_KEY, AUTOCONNECT_PLIST_KEY, autoconnect_source_digest,
};
use crate::toolchain::{EnvSnapshot, child_stderr_stdio};

/// Staged app resources plus resolved `xtool.yml` icon path.
#[derive(Debug, Clone, Default)]
pub struct StagedResources {
    /// Relative paths under `app_root` (e.g. `"Resources/main.jsbundle"`).
    pub entries: Vec<String>,
    /// Optional absolute path to the resolved Expo app icon for `xtool.yml`.
    pub icon_path: Option<String>,
}

/// Inputs for staging all Expo app bundle resources inside `app_root`.
#[derive(Debug, Clone)]
pub struct ResourceStageRequest<'a> {
    /// Target Expo project directory.
    pub project_dir: &'a Path,
    /// Generated/existing `ios/<App>` source folder containing `Info.plist`.
    pub app_ios_src: &'a Path,
    /// App target name (for example `Harbour`).
    pub app_name: &'a str,
    /// App bundle identifier.
    pub bundle_id: &'a str,
    /// Path to exported `main.jsbundle`.
    pub js_bundle_path: &'a Path,
    /// Directory containing exported Metro assets (`<dir>/assets`).
    pub bundle_assets_dir: &'a Path,
    /// Resolved absolute JS entry file path (for `expo-updates` resource generation).
    pub js_entry_path: Option<&'a Path>,
    /// Optional resolved `expo-updates` package root.
    pub expo_updates_root: Option<&'a Path>,
    /// Optional parsed `expo config --type public --json` document.
    pub expo_public_config: Option<&'a serde_json::Value>,
    /// Resolved React Native autolinking manifest (for `react-native-svg` metallibs).
    pub rn_manifest: &'a RnAutolinkingManifest,
    /// Node.js binary path.
    pub node_bin: &'a Path,
    /// Metro port substituted into `$(RCT_METRO_PORT)`.
    pub metro_port: u16,
    /// Optional `REACT_NATIVE_PACKAGER_HOSTNAME` written into `Resources/ip.txt`.
    pub packager_host: Option<&'a str>,
    /// True when staging resources for an iOS Simulator bundle.
    pub is_simulator: bool,
    /// Whether to copy/embed `main.jsbundle` and `assets/` inside `Resources/` (skip on Debug
    /// simulator builds backed by a live Metro server so `RCTBundleURLProvider` never falls back to
    /// an embedded `__DEV__` file bundle).
    pub embed_js_bundle: bool,
    /// Whether the staged sources include the generated dev-launcher auto-connect subscriber.
    pub dev_launcher_autoconnect: bool,
    /// Optional Darwin SDK version (for example `"27.0"`) stamped into `Info.plist`.
    pub sdk_version: Option<&'a str>,
    /// Environment searched for the tools that convert SVG and PDF images.
    pub env: &'a EnvSnapshot,
}

/// Stages `Info.plist` and all runtime bundles/assets inside `app_root/Resources/`.
///
/// # Errors
///
/// Returns [`XdevError`] if reading `Info.plist`, staging assets, or generating resource bundles
/// fails.
pub fn stage_expo_app_resources(
    app_root: &SafeOutputRoot,
    req: &ResourceStageRequest<'_>,
) -> Result<StagedResources, XdevError> {
    let raw_plist_path = req.app_ios_src.join("Info.plist");
    let raw_plist =
        fs::read(&raw_plist_path).map_err(|err| XdevError::io(&raw_plist_path, &err))?;
    let device_family = resolve_device_family(req.expo_public_config);
    let vars = BTreeMap::from([
        ("DEVELOPMENT_LANGUAGE".to_owned(), "en".to_owned()),
        ("EXECUTABLE_NAME".to_owned(), req.app_name.to_owned()),
        ("PRODUCT_MODULE_NAME".to_owned(), req.app_name.to_owned()),
        (
            "PRODUCT_BUNDLE_IDENTIFIER".to_owned(),
            req.bundle_id.to_owned(),
        ),
        ("PRODUCT_NAME".to_owned(), req.app_name.to_owned()),
        ("PRODUCT_BUNDLE_PACKAGE_TYPE".to_owned(), "APPL".to_owned()),
        ("RCT_METRO_PORT".to_owned(), req.metro_port.to_string()),
    ]);
    crate::build_common::reset_generated(app_root, "Resources")?;
    let res_dir = app_root
        .open_subdir(Path::new("Resources"))?
        .path()
        .to_path_buf();

    let compiled_stems = stage_launch_storyboards(app_root, req.app_ios_src)?;
    let requested_storyboard = extract_launch_storyboard_name(&raw_plist);
    let matched_storyboard = requested_storyboard
        .as_deref()
        .and_then(|name| compiled_stems.iter().find(|stem| stem.as_str() == name))
        .map(String::as_str);
    let mut prepared_plist = prepare_ios_info_plist_with_launch_storyboard(
        &raw_plist,
        &vars,
        &device_family,
        matched_storyboard,
    )?;
    let has_compiled_bundle_icons = stage_asset_catalogs(
        app_root,
        &res_dir,
        req.app_ios_src,
        req.is_simulator,
        &device_family,
        &mut prepared_plist,
        req.env,
    )?;
    stamp_dev_client_keys(&mut prepared_plist, req)?;
    if let Some(sdk_ver) = req.sdk_version {
        prepared_plist = stamp_ios_sdk_info_plist(&prepared_plist, sdk_ver, req.is_simulator)?;
    }
    app_root.write_if_changed(&app_root.path().join("Info.plist"), &prepared_plist)?;

    stage_core_bundle_files(app_root, &res_dir, req)?;
    stage_pbxproj_app_resources(app_root, &res_dir, req)?;
    stage_ui_app_fonts(
        app_root,
        &res_dir,
        req.project_dir,
        req.app_ios_src,
        &prepared_plist,
    )?;
    stage_ex_constants_bundle(app_root, &res_dir, req.expo_public_config)?;
    stage_ex_updates_bundle(app_root, &res_dir, req)?;
    stage_rnsvg_filters_bundle(app_root, &res_dir, req.rn_manifest, req.is_simulator)?;

    let entries = list_staged_resource_entries(&res_dir)?;
    let icon_path = if has_compiled_bundle_icons {
        None
    } else {
        resolve_icon_path(req.project_dir, req.expo_public_config)
    };
    Ok(StagedResources { entries, icon_path })
}

pub(crate) fn extract_launch_storyboard_name(raw_plist: &[u8]) -> Option<String> {
    let val = plist::from_bytes::<plist::Value>(raw_plist).ok()?;
    let raw = val
        .as_dictionary()?
        .get("UILaunchStoryboardName")
        .and_then(plist::Value::as_string)?
        .trim();
    let trimmed = raw.strip_suffix(".storyboard").unwrap_or(raw);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn safe_storyboard_stem(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?.trim();
    let valid = !stem.is_empty()
        && !stem.starts_with('.')
        && !stem.contains("..")
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    valid.then_some(stem)
}

fn collect_storyboard_files(dir: &Path) -> Result<Vec<PathBuf>, XdevError> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))?;
    let mut files = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(dir, &err))?;
        let path = entry.path();
        let is_regular = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file());
        let is_sb = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("storyboard"));
        if is_regular && is_sb {
            files.push(path);
        }
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(files)
}

pub(crate) fn stage_launch_storyboards(
    app_root: &SafeOutputRoot,
    app_ios_src: &Path,
) -> Result<Vec<String>, XdevError> {
    let mut staged_stems = Vec::new();
    let mut seen = BTreeSet::new();
    for dir in [app_ios_src.to_path_buf(), app_ios_src.join("Base.lproj")] {
        for src in collect_storyboard_files(&dir)? {
            let Some(stem) = safe_storyboard_stem(&src) else {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("unsafe storyboard filename: {}", src.display()),
                ));
            };
            if !seen.insert(stem.to_owned()) {
                continue;
            }
            let raw = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
            let xml = String::from_utf8_lossy(&raw);
            let rel_dir = format!("Resources/{stem}.storyboardc");
            compile_launch_storyboard_to_dir(&xml, app_root, Path::new(&rel_dir))?;
            staged_stems.push(stem.to_owned());
        }
    }
    staged_stems.sort();
    Ok(staged_stems)
}

fn discover_expo_xcassets(app_ios_src: &Path) -> Result<Vec<PathBuf>, XdevError> {
    if !app_ios_src.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(app_ios_src).map_err(|err| XdevError::io(app_ios_src, &err))?;
    let mut catalogs = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(app_ios_src, &err))?;
        let path = entry.path();
        let is_real_dir =
            fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        let is_xcassets = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xcassets"));
        if is_real_dir && is_xcassets {
            catalogs.push(path);
        }
    }
    catalogs.sort();
    Ok(catalogs)
}

fn detect_catalog_app_icon(catalogs: &[PathBuf]) -> Option<String> {
    for cat in catalogs {
        if cat.join("AppIcon.appiconset").is_dir() {
            return Some("AppIcon".to_owned());
        }
    }
    for cat in catalogs {
        let Ok(entries) = fs::read_dir(cat) else {
            continue;
        };
        let mut names = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("appiconset"))
                && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
            {
                names.push(stem.to_owned());
            }
        }
        names.sort();
        if let Some(first) = names.into_iter().next() {
            return Some(first);
        }
    }
    None
}

pub(crate) fn stage_asset_catalogs(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    app_ios_src: &Path,
    is_simulator: bool,
    device_family: &[i64],
    prepared_plist: &mut Vec<u8>,
    env: &EnvSnapshot,
) -> Result<bool, XdevError> {
    let catalogs = discover_expo_xcassets(app_ios_src)?;
    if catalogs.is_empty() {
        return Ok(false);
    }
    crate::build_common::reset_generated(app_root, ".actool-stage")?;
    let stage = app_root.open_subdir(Path::new(".actool-stage"))?;
    let stage_dir = stage.path().to_path_buf();
    let app_icon = detect_catalog_app_icon(&catalogs);
    let args = actool_compile_args(
        &stage_dir,
        &catalogs,
        app_icon.as_deref(),
        is_simulator,
        device_family,
    );
    let res = compile_and_copy_catalogs(
        app_root,
        res_dir,
        &stage_dir,
        app_icon.as_deref(),
        &args,
        prepared_plist,
        env,
    );
    drop(fs::remove_dir_all(&stage_dir));
    res
}

fn actool_compile_args(
    stage_dir: &Path,
    catalogs: &[PathBuf],
    app_icon: Option<&str>,
    is_simulator: bool,
    device_family: &[i64],
) -> Vec<String> {
    let has_accent = catalogs
        .iter()
        .any(|c| c.join("AccentColor.colorset").is_dir());
    let mut args = vec![
        "--compile".to_owned(),
        stage_dir.join("compiled").to_string_lossy().into_owned(),
        "--output-partial-info-plist".to_owned(),
        stage_dir
            .join("partial.plist")
            .to_string_lossy()
            .into_owned(),
        "--platform".to_owned(),
        if is_simulator {
            "iphonesimulator"
        } else {
            "iphoneos"
        }
        .to_owned(),
        "--minimum-deployment-target".to_owned(),
        "17.0".to_owned(),
        "--target-device".to_owned(),
        "iphone".to_owned(),
    ];
    if device_family.contains(&2) {
        args.push("--target-device".to_owned());
        args.push("ipad".to_owned());
    }
    if let Some(icon) = app_icon {
        args.push("--app-icon".to_owned());
        args.push(icon.to_owned());
    }
    if has_accent {
        args.push("--accent-color".to_owned());
        args.push("AccentColor".to_owned());
    }
    for cat in catalogs {
        args.push(cat.to_string_lossy().into_owned());
    }
    args
}

fn compile_and_copy_catalogs(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    stage_dir: &Path,
    app_icon: Option<&str>,
    args: &[String],
    prepared_plist: &mut Vec<u8>,
    env: &EnvSnapshot,
) -> Result<bool, XdevError> {
    let compile_dir = stage_dir.join("compiled");
    let mut out = Vec::new();
    let mut err = Vec::new();
    let rc = run_actool_with_rasterizers(args, env, &mut out, &mut err);
    if rc != 0 {
        let msg = String::from_utf8_lossy(&err).trim().to_owned();
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("actool failed compiling Expo asset catalogs: {msg}"),
        ));
    }
    // A successful run writes only warnings.
    drop(std::io::stderr().write_all(&err));

    let car_src = compile_dir.join("Assets.car");
    if car_src.is_file() {
        let bytes = fs::read(&car_src).map_err(|e| XdevError::io(&car_src, &e))?;
        app_root.write_regenerable_if_changed(&res_dir.join("Assets.car"), &bytes)?;
    }
    if let Some(icon) = app_icon {
        for suffix in ["60x60@2x.png", "76x76@2x~ipad.png"] {
            let file_name = format!("{icon}{suffix}");
            let loose_src = compile_dir.join(&file_name);
            if loose_src.is_file() {
                let bytes = fs::read(&loose_src).map_err(|e| XdevError::io(&loose_src, &e))?;
                app_root.write_regenerable_if_changed(&res_dir.join(&file_name), &bytes)?;
            }
        }
    }
    merge_partial_info_plist(&stage_dir.join("partial.plist"), prepared_plist)
}

fn merge_partial_plist_dict(
    main_dict: &mut plist::Dictionary,
    partial_dict: plist::Dictionary,
    overwrite_scalars: bool,
) {
    for (k, v) in partial_dict {
        let child_overwrite = overwrite_scalars || k == "CFBundlePrimaryIcon";
        match (main_dict.get_mut(&k), v) {
            (Some(plist::Value::Dictionary(existing)), plist::Value::Dictionary(incoming)) => {
                merge_partial_plist_dict(existing, incoming, child_overwrite);
            }
            (Some(slot), incoming) if overwrite_scalars => {
                *slot = incoming;
            }
            (Some(_), _) => {}
            (None, incoming) => {
                main_dict.insert(k, incoming);
            }
        }
    }
}

fn merge_partial_info_plist(
    partial_path: &Path,
    prepared_plist: &mut Vec<u8>,
) -> Result<bool, XdevError> {
    if !partial_path.is_file() {
        return Ok(false);
    }
    let partial_raw = fs::read(partial_path).map_err(|e| XdevError::io(partial_path, &e))?;
    let Ok(partial_val) = plist::from_bytes::<plist::Value>(&partial_raw) else {
        return Ok(false);
    };
    let Some(partial_dict) = partial_val.into_dictionary() else {
        return Ok(false);
    };
    if partial_dict.is_empty() {
        return Ok(false);
    }
    let has_bundle_icons = partial_dict.contains_key("CFBundleIcons");
    let mut main_val = plist::from_bytes::<plist::Value>(prepared_plist).map_err(|e| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed reparsing staged Info.plist: {e}"),
        )
    })?;
    if let Some(main_dict) = main_val.as_dictionary_mut() {
        merge_partial_plist_dict(main_dict, partial_dict, false);
    }
    let mut encoded = Vec::new();
    main_val.to_writer_xml(&mut encoded).map_err(|e| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed serializing merged Info.plist: {e}"),
        )
    })?;
    encoded.push(b'\n');
    *prepared_plist = encoded;
    Ok(has_bundle_icons)
}

fn insert_info_plist_value_if_absent(
    prepared_plist: &mut Vec<u8>,
    key: &str,
    value: plist::Value,
) -> Result<(), XdevError> {
    let Ok(mut val) = plist::from_bytes::<plist::Value>(prepared_plist) else {
        return Ok(());
    };
    let Some(dict) = val.as_dictionary_mut() else {
        return Ok(());
    };
    if dict.contains_key(key) {
        return Ok(());
    }
    dict.insert(key.to_owned(), value);
    let mut encoded = Vec::new();
    val.to_writer_xml(&mut encoded).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed serializing Info.plist with {key}: {err}"),
        )
    })?;
    encoded.push(b'\n');
    *prepared_plist = encoded;
    Ok(())
}

fn stamp_dev_client_keys(
    prepared_plist: &mut Vec<u8>,
    req: &ResourceStageRequest<'_>,
) -> Result<(), XdevError> {
    if !req.embed_js_bundle
        && let Some(host) = req.packager_host.map(str::trim).filter(|h| !h.is_empty())
    {
        let url = crate::build_common::format_dev_server_http_url(host, req.metro_port);
        insert_info_plist_value_if_absent(
            prepared_plist,
            "DEV_CLIENT_DEFAULT_LAUNCHER_URL",
            plist::Value::String(url),
        )?;
    }
    if req.dev_launcher_autoconnect {
        insert_info_plist_value_if_absent(
            prepared_plist,
            AUTOCONNECT_PLIST_KEY,
            plist::Value::Boolean(true),
        )?;
        insert_info_plist_value_if_absent(
            prepared_plist,
            AUTOCONNECT_DIGEST_PLIST_KEY,
            plist::Value::String(autoconnect_source_digest()),
        )?;
    }
    Ok(())
}

fn stage_core_bundle_files(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    req: &ResourceStageRequest<'_>,
) -> Result<(), XdevError> {
    let bundle_dst = res_dir.join("main.jsbundle");
    let assets_dst = res_dir.join("assets");
    if req.embed_js_bundle {
        crate::build_common::require_bundle(req.js_bundle_path)?;
        let js_bytes =
            fs::read(req.js_bundle_path).map_err(|err| XdevError::io(req.js_bundle_path, &err))?;
        app_root.write_regenerable_if_changed(&bundle_dst, &js_bytes)?;
        let exported_assets = req.bundle_assets_dir.join("assets");
        if exported_assets.is_dir() {
            copy_tree_into_safe_root(app_root, &exported_assets, &assets_dst)?;
        }
    }
    let ip_txt = res_dir.join("ip.txt");
    if let Some(host) = req.packager_host {
        app_root.write_regenerable_if_changed(&ip_txt, format!("{host}\n").as_bytes())?;
    }
    let expo_plist = req.app_ios_src.join("Supporting/Expo.plist");
    if expo_plist.is_file() {
        let bytes = fs::read(&expo_plist).map_err(|err| XdevError::io(&expo_plist, &err))?;
        app_root.write_regenerable_if_changed(&res_dir.join("Expo.plist"), &bytes)?;
    }
    Ok(())
}

fn is_safe_plain_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn should_skip_pbxproj_resource(rel: &str) -> bool {
    let Some(file_name) = Path::new(rel).file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    if file_name.eq_ignore_ascii_case("info.plist") || file_name.eq_ignore_ascii_case("expo.plist")
    {
        return true;
    }
    let Some(ext) = Path::new(file_name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "xcassets"
            | "storyboard"
            | "xib"
            | "xcstrings"
            | "entitlements"
            | "xcconfig"
            | "swift"
            | "m"
            | "mm"
            | "c"
            | "cc"
            | "cpp"
            | "cxx"
            | "h"
            | "hpp"
            | "pch"
            | "modulemap"
            | "framework"
            | "xcframework"
            | "a"
            | "dylib"
            | "xcodeproj"
            | "xcworkspace"
            | "podspec"
    )
}

pub(crate) fn stage_one_pbxproj_resource(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    app_ios_src: &Path,
    srcroot: &Path,
    project_canon: &Path,
    rel: &str,
) -> Result<bool, XdevError> {
    if rel.contains('\\') || should_skip_pbxproj_resource(rel) {
        return Ok(false);
    }
    let Some(file_name) = Path::new(rel).file_name().and_then(|n| n.to_str()) else {
        return Ok(false);
    };
    if !is_safe_plain_filename(file_name) || res_dir.join(file_name).exists() {
        return Ok(false);
    }
    let direct = srcroot.join(rel);
    let candidate = if direct.exists() || rel.contains("..") {
        direct
    } else {
        app_ios_src.join(rel)
    };
    let Ok(src_canon) = fs::canonicalize(&candidate) else {
        return Ok(false);
    };
    if !src_canon.starts_with(project_canon) {
        return Ok(false);
    }
    let Ok(meta) = fs::metadata(&src_canon) else {
        return Ok(false);
    };
    if meta.is_dir() {
        if src_canon == project_canon
            || app_root.path().starts_with(&src_canon)
            || fs::symlink_metadata(&candidate).is_ok_and(|m| m.is_symlink())
        {
            return Ok(false);
        }
        return stage_pbx_resource_folder(app_root, &src_canon, &res_dir.join(file_name));
    }
    if !meta.is_file() || meta.len() > PBX_RESOURCE_FILE_BYTES_MAX {
        return Ok(false);
    }
    let bytes = fs::read(&src_canon).map_err(|err| XdevError::io(&src_canon, &err))?;
    app_root.write_regenerable_if_changed(&res_dir.join(file_name), &bytes)?;
    Ok(true)
}

/// Xcode folder references preserve nested paths (e.g. a Safari extension's scripts).
/// Bound the walk and skip links even if a linked file is inside the project.
fn stage_pbx_resource_folder(
    app_root: &SafeOutputRoot,
    source: &Path,
    destination: &Path,
) -> Result<bool, XdevError> {
    const ENTRIES_MAX: usize = 16_384;
    let mut pending = vec![(source.to_owned(), destination.to_owned())];
    let mut remaining = ENTRIES_MAX;
    let mut staged = false;
    while let Some((dir, out)) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))? {
            remaining = remaining.checked_sub(1).ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    "too many entries in resource folder",
                )
            })?;
            let entry = entry.map_err(|err| XdevError::io(&dir, &err))?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|n| is_safe_plain_filename(n)) else {
                continue;
            };
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|err| XdevError::io(&path, &err))?;
            if kind.is_dir() && !matches!(name, "node_modules" | "Pods" | "DerivedData") {
                pending.push((path, out.join(name)));
            } else if kind.is_file() && !should_skip_pbxproj_resource(name) {
                let bytes =
                    crate::build_common::read_bounded_bytes(&path, PBX_RESOURCE_FILE_BYTES_MAX)
                        .map_err(|err| XdevError::io(&path, &err))?;
                app_root.write_regenerable_if_changed(&out.join(name), &bytes)?;
                staged = true;
            }
        }
    }
    Ok(staged)
}

fn stage_pbxproj_app_resources(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    req: &ResourceStageRequest<'_>,
) -> Result<(), XdevError> {
    let project_ios = req.project_dir.join("ios");
    let Some((pbx_path, meta)) =
        crate::build_common::find_ios_pbxproj(&project_ios, Some(req.app_name))?
    else {
        return Ok(());
    };
    let Some(target) = meta
        .primary_ios_app_target(Some(req.app_name))
        .or_else(|| meta.primary_ios_app_target(None))
    else {
        return Ok(());
    };
    if target.resource_files.is_empty() {
        return Ok(());
    }
    let Some(srcroot) = pbx_path.parent().and_then(Path::parent) else {
        return Ok(());
    };
    let Ok(project_canon) = fs::canonicalize(req.project_dir) else {
        return Ok(());
    };
    let mut staged_count: usize = 0;
    for rel in &target.resource_files {
        if staged_count >= PBX_RESOURCES_STAGED_MAX {
            break;
        }
        if stage_one_pbxproj_resource(
            app_root,
            res_dir,
            req.app_ios_src,
            srcroot,
            &project_canon,
            rel,
        )? {
            staged_count = staged_count.saturating_add(1);
        }
    }
    Ok(())
}

fn should_skip_font_search_dir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(name, "Pods" | "build" | "DerivedData" | "node_modules")
        || name.ends_with(".xcodeproj")
        || name.ends_with(".xcworkspace")
        || name.ends_with(".xcassets")
        || name.ends_with(".framework")
        || name.ends_with(".xcframework")
        || name.ends_with(".bundle")
}

fn walk_font_candidates(
    root: &Path,
    project_canon: &Path,
    limit: usize,
) -> Result<Vec<PathBuf>, XdevError> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut stack = vec![root.to_path_buf()];
    let mut out = Vec::new();
    while let Some(dir) = stack.pop() {
        if out.len() >= limit {
            break;
        }
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry_res in entries {
            let entry = entry_res.map_err(|err| XdevError::io(&dir, &err))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|err| XdevError::io(&path, &err))?;
            if file_type.is_dir() {
                let name = entry.file_name();
                if !should_skip_font_search_dir(&name.to_string_lossy()) {
                    stack.push(path);
                }
            } else if file_type.is_file()
                && let Ok(canon) = fs::canonicalize(&path)
                && canon.starts_with(project_canon)
            {
                out.push(canon);
                if out.len() >= limit {
                    break;
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

fn stage_ui_app_fonts(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    project_dir: &Path,
    app_ios_src: &Path,
    prepared_plist_xml: &[u8],
) -> Result<(), XdevError> {
    let Ok(val) = plist::from_bytes::<plist::Value>(prepared_plist_xml) else {
        return Ok(());
    };
    let Some(fonts) = val
        .as_dictionary()
        .and_then(|d| d.get("UIAppFonts"))
        .and_then(plist::Value::as_array)
    else {
        return Ok(());
    };
    let mut remaining: BTreeSet<String> = fonts
        .iter()
        .filter_map(plist::Value::as_string)
        .filter(|name| is_safe_plain_filename(name) && !res_dir.join(name).exists())
        .map(str::to_owned)
        .collect();
    if remaining.is_empty() {
        return Ok(());
    }
    let Ok(project_canon) = fs::canonicalize(project_dir) else {
        return Ok(());
    };
    let search_roots = [
        project_dir.join("assets/fonts"),
        project_dir.join("assets"),
        app_ios_src.to_path_buf(),
        project_dir.join("ios"),
    ];
    for search_root in search_roots {
        if remaining.is_empty() {
            break;
        }
        for candidate in walk_font_candidates(&search_root, &project_canon, FONT_SEARCH_FILES_MAX)?
        {
            let Some(file_name) = candidate.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !remaining.remove(file_name) {
                continue;
            }
            let bytes = fs::read(&candidate).map_err(|err| XdevError::io(&candidate, &err))?;
            app_root.write_regenerable_if_changed(&res_dir.join(file_name), &bytes)?;
        }
    }
    Ok(())
}

fn stage_ex_constants_bundle(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    expo_config: Option<&serde_json::Value>,
) -> Result<(), XdevError> {
    let Some(cfg) = expo_config else {
        return Ok(());
    };
    let bundle_dir = res_dir.join("EXConstants.bundle");
    let json = serde_json::to_vec(cfg).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed serializing expo public config: {err}"),
        )
    })?;
    app_root.write_regenerable_if_changed(&bundle_dir.join("app.config"), &json)?;
    let info = build_bundle_info_plist("org.expo.EXConstants", "EXConstants", "BNDL", None, None)?;
    app_root.write_regenerable_if_changed(&bundle_dir.join("Info.plist"), &info)?;
    Ok(())
}

fn stage_ex_updates_bundle(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    req: &ResourceStageRequest<'_>,
) -> Result<(), XdevError> {
    let Some(updates_root) = req.expo_updates_root else {
        return Ok(());
    };
    let script = updates_root.join("utils/build/createUpdatesResources.js");
    if !script.is_file() {
        return Ok(());
    }
    let Some(entry) = req.js_entry_path else {
        return Ok(());
    };
    let bundle_dir = res_dir.join("EXUpdates.bundle");
    fs::create_dir_all(&bundle_dir).map_err(|err| XdevError::io(&bundle_dir, &err))?;
    let status = Command::new(req.node_bin)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .args([
            script.to_string_lossy().as_ref(),
            "ios",
            req.project_dir.to_string_lossy().as_ref(),
            bundle_dir.to_string_lossy().as_ref(),
            "only-fingerprint",
            entry.to_string_lossy().as_ref(),
            "development",
        ])
        .current_dir(req.project_dir)
        .stdin(Stdio::null())
        .stdout(child_stderr_stdio())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed running createUpdatesResources.js: {err}"),
            )
        })?;
    if !status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("createUpdatesResources.js exited with status {status}"),
        ));
    }
    let info = build_bundle_info_plist("org.expo.EXUpdates", "EXUpdates", "BNDL", None, None)?;
    app_root.write_regenerable_if_changed(&bundle_dir.join("Info.plist"), &info)?;
    Ok(())
}

fn stage_rnsvg_filters_bundle(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    rn_manifest: &RnAutolinkingManifest,
    is_simulator: bool,
) -> Result<(), XdevError> {
    let Some(svg_dep) = rn_manifest.dependencies.get("react-native-svg") else {
        return Ok(());
    };
    let metal_dir = svg_dep.root.join("apple/Filters/MetalCI");
    if !metal_dir.is_dir() {
        return Ok(());
    }
    let files = walk_files_under(&metal_dir)?;
    let suffix = if is_simulator {
        ".iphonesimulator.metallib"
    } else {
        ".iphoneos.metallib"
    };
    let selected: Vec<_> = files
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(suffix))
        })
        .collect();

    let bundle_dir = res_dir.join("RNSVGFilters.bundle");
    for path in &selected {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let bytes = fs::read(path).map_err(|err| XdevError::io(path, &err))?;
            app_root.write_regenerable_if_changed(&bundle_dir.join(name), &bytes)?;
        }
    }
    if !selected.is_empty() {
        let info = build_bundle_info_plist(
            "org.reactnative.RNSVGFilters",
            "RNSVGFilters",
            "BNDL",
            None,
            None,
        )?;
        app_root.write_regenerable_if_changed(&bundle_dir.join("Info.plist"), &info)?;
    }
    Ok(())
}

fn resolve_device_family(expo_config: Option<&serde_json::Value>) -> Vec<i64> {
    let Some(ios) = expo_config.and_then(|c| c.get("ios")) else {
        return vec![1];
    };
    if ios.get("isTabletOnly").and_then(serde_json::Value::as_bool) == Some(true) {
        return vec![2];
    }
    if ios
        .get("supportsTablet")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return vec![1, 2];
    }
    vec![1]
}

fn resolve_icon_path(
    project_dir: &Path,
    expo_config: Option<&serde_json::Value>,
) -> Option<String> {
    let rel = expo_config?
        .get("icon")
        .and_then(serde_json::Value::as_str)?;
    let full = project_dir.join(rel);
    full.is_file().then(|| full.to_string_lossy().into_owned())
}

pub(crate) fn list_staged_resource_entries(res_dir: &Path) -> Result<Vec<String>, XdevError> {
    let mut names = Vec::new();
    let entries = fs::read_dir(res_dir).map_err(|err| XdevError::io(res_dir, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(res_dir, &err))?;
        names.push(format!("Resources/{}", entry.file_name().to_string_lossy()));
    }
    names.sort();
    Ok(names)
}

fn copy_tree_into_safe_root(
    app_root: &SafeOutputRoot,
    src_dir: &Path,
    dest_dir: &Path,
) -> Result<(), XdevError> {
    for file in walk_files_under(src_dir)? {
        let rel = file.strip_prefix(src_dir).unwrap_or(&file);
        let bytes = fs::read(&file).map_err(|err| XdevError::io(&file, &err))?;
        app_root.write_regenerable_if_changed(&dest_dir.join(rel), &bytes)?;
    }
    Ok(())
}

fn walk_files_under(root: &Path) -> Result<Vec<PathBuf>, XdevError> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut stack = vec![root.to_path_buf()];
    let mut out = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| XdevError::io(&dir, &err))?;
            let path = entry.path();
            if entry
                .file_type()
                .map_err(|err| XdevError::io(&path, &err))?
                .is_dir()
            {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::test_support::{mock_rasterizer_env, write_vector_imageset};

    fn create_resource_fixture(dir: &Path) -> (PathBuf, PathBuf, RnAutolinkingManifest, PathBuf) {
        let proj = dir.join("app-proj");
        let app_ios = proj.join("ios/DemoApp");
        fs::create_dir_all(app_ios.join("Supporting")).unwrap();
        fs::create_dir_all(proj.join("assets/fonts")).unwrap();
        fs::write(proj.join("assets/fonts/Inter.ttf"), b"fontbytes").unwrap();
        fs::write(proj.join("icon.png"), b"png").unwrap();

        let plist_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>$(EXECUTABLE_NAME)</string>
  <key>UIAppFonts</key><array><string>Inter.ttf</string></array>
</dict></plist>"#;
        fs::write(app_ios.join("Info.plist"), plist_xml).unwrap();
        fs::write(app_ios.join("Supporting/Expo.plist"), "<plist/>").unwrap();

        let svg_root = dir.join("rn-svg");
        fs::create_dir_all(svg_root.join("apple/Filters/MetalCI")).unwrap();
        fs::write(
            svg_root.join("apple/Filters/MetalCI/default.iphoneos.metallib"),
            b"metal",
        )
        .unwrap();

        let mut rn_deps = BTreeMap::new();
        rn_deps.insert(
            "react-native-svg".to_owned(),
            xdev_core::autolinking::RnDependencyEntry {
                root: svg_root,
                name: Some("react-native-svg".to_owned()),
                platforms: xdev_core::autolinking::RnDependencyPlatforms::default(),
            },
        );
        let js_bundle = dir.join("main.jsbundle");
        fs::write(&js_bundle, b"console.log(1);").unwrap();
        (
            proj,
            app_ios,
            RnAutolinkingManifest {
                dependencies: rn_deps,
            },
            js_bundle,
        )
    }

    #[test]
    fn stages_info_plist_constants_fonts_and_rnsvg_metallibs_inside_safe_root() {
        let dir = TempDir::new().unwrap();
        let (proj, app_ios, rn_manifest, js_bundle) = create_resource_fixture(dir.path());
        let cfg = serde_json::json!({
            "icon": "icon.png",
            "ios": { "supportsTablet": true }
        });

        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let req = ResourceStageRequest {
            project_dir: &proj,
            app_ios_src: &app_ios,
            app_name: "DemoApp",
            bundle_id: "dev.stackflip.demo",
            js_bundle_path: &js_bundle,
            bundle_assets_dir: &dir.path().join("bundle-assets"),
            js_entry_path: None,
            expo_updates_root: None,
            expo_public_config: Some(&cfg),
            rn_manifest: &rn_manifest,
            node_bin: Path::new("node"),
            metro_port: 8081,
            packager_host: Some("192.168.1.5"),
            is_simulator: false,
            embed_js_bundle: true,
            dev_launcher_autoconnect: false,
            sdk_version: None,
            env: &EnvSnapshot::default(),
        };
        let staged = stage_expo_app_resources(&out_root, &req).unwrap();
        for entry in [
            "Resources/main.jsbundle",
            "Resources/Inter.ttf",
            "Resources/EXConstants.bundle",
            "Resources/RNSVGFilters.bundle",
            "Resources/ip.txt",
        ] {
            assert!(staged.entries.contains(&entry.to_owned()), "{entry}");
        }
        assert!(staged.icon_path.is_some());
        let embedded_plist = fs::read_to_string(out_root.path().join("Info.plist")).unwrap();
        assert!(!embedded_plist.contains("DEV_CLIENT_DEFAULT_LAUNCHER_URL"));

        // Live-Metro Debug mode strips stale main.jsbundle while preserving ip.txt & Expo.plist.
        let mut live_req = req;
        live_req.embed_js_bundle = false;
        live_req.is_simulator = true;
        fs::write(out_root.path().join("Resources/main.hbc"), b"stale").unwrap();
        let live_staged = stage_expo_app_resources(&out_root, &live_req).unwrap();
        assert!(
            !live_staged
                .entries
                .contains(&"Resources/main.jsbundle".to_owned())
        );
        assert!(!out_root.path().join("Resources/main.jsbundle").exists());
        assert!(!out_root.path().join("Resources/main.hbc").exists());
        assert!(
            !out_root
                .path()
                .join("Resources/RNSVGFilters.bundle")
                .exists()
        );
        assert!(out_root.path().join("Resources/ip.txt").is_file());
        assert!(out_root.path().join("Resources/Expo.plist").is_file());
        let sim_live_plist = fs::read_to_string(out_root.path().join("Info.plist")).unwrap();
        assert!(sim_live_plist.contains("<key>DEV_CLIENT_DEFAULT_LAUNCHER_URL</key>"));
        assert!(sim_live_plist.contains("<string>http://192.168.1.5:8081</string>"));
    }

    #[test]
    fn injects_or_preserves_default_launcher_url_for_usb_live_metro() {
        let dir = TempDir::new().unwrap();
        let (proj, app_ios, rn_manifest, js_bundle) = create_resource_fixture(dir.path());
        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let usb_req = ResourceStageRequest {
            project_dir: &proj,
            app_ios_src: &app_ios,
            app_name: "DemoApp",
            bundle_id: "dev.stackflip.demo",
            js_bundle_path: &js_bundle,
            bundle_assets_dir: &dir.path().join("bundle-assets"),
            js_entry_path: None,
            expo_updates_root: None,
            expo_public_config: None,
            rn_manifest: &rn_manifest,
            node_bin: Path::new("node"),
            metro_port: 8081,
            packager_host: Some("192.168.1.5"),
            is_simulator: false,
            embed_js_bundle: false,
            dev_launcher_autoconnect: false,
            sdk_version: Some("27.0"),
            env: &EnvSnapshot::default(),
        };
        let marker = || {
            let value =
                plist::from_file::<_, plist::Value>(out_root.path().join("Info.plist")).unwrap();
            let dict = value.as_dictionary();
            (
                dict.and_then(|d| d.get("XDEV_DEV_LAUNCHER_AUTOCONNECT"))
                    .and_then(plist::Value::as_boolean),
                dict.and_then(|d| d.get("XDEV_DEV_LAUNCHER_AUTOCONNECT_SHA"))
                    .and_then(plist::Value::as_string)
                    .map(str::to_owned),
            )
        };
        let mut autoconnect_req = usb_req.clone();
        autoconnect_req.dev_launcher_autoconnect = true;
        stage_expo_app_resources(&out_root, &autoconnect_req).unwrap();
        assert_eq!(marker(), (Some(true), Some(autoconnect_source_digest())));
        stage_expo_app_resources(&out_root, &usb_req).unwrap();
        assert_eq!(marker(), (None, None));
        let usb_live_plist = fs::read_to_string(out_root.path().join("Info.plist")).unwrap();
        assert!(usb_live_plist.contains("<key>DEV_CLIENT_DEFAULT_LAUNCHER_URL</key>"));
        assert!(usb_live_plist.contains("<string>http://192.168.1.5:8081</string>"));
        assert!(usb_live_plist.contains("<string>iphoneos</string>"));
        assert!(usb_live_plist.contains("<string>27.0</string>"));
        assert!(usb_live_plist.contains("<string>iphoneos27.0</string>"));
    }

    #[test]
    fn preserves_existing_default_launcher_url_in_info_plist() {
        let dir = TempDir::new().unwrap();
        let (proj, app_ios, rn_manifest, js_bundle) = create_resource_fixture(dir.path());
        fs::write(
            app_ios.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>$(EXECUTABLE_NAME)</string>
  <key>DEV_CLIENT_DEFAULT_LAUNCHER_URL</key><string>https://custom.dev:9000</string>
</dict></plist>"#,
        )
        .unwrap();

        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let req = ResourceStageRequest {
            project_dir: &proj,
            app_ios_src: &app_ios,
            app_name: "DemoApp",
            bundle_id: "dev.stackflip.demo",
            js_bundle_path: &js_bundle,
            bundle_assets_dir: &dir.path().join("bundle-assets"),
            js_entry_path: None,
            expo_updates_root: None,
            expo_public_config: None,
            rn_manifest: &rn_manifest,
            node_bin: Path::new("node"),
            metro_port: 8081,
            packager_host: Some("192.168.1.5"),
            is_simulator: false,
            embed_js_bundle: false,
            dev_launcher_autoconnect: false,
            sdk_version: None,
            env: &EnvSnapshot::default(),
        };
        stage_expo_app_resources(&out_root, &req).unwrap();
        let plist_val =
            plist::from_file::<_, plist::Value>(out_root.path().join("Info.plist")).unwrap();
        let default_url = plist_val
            .as_dictionary()
            .and_then(|d| d.get("DEV_CLIENT_DEFAULT_LAUNCHER_URL"))
            .and_then(plist::Value::as_string);
        assert_eq!(default_url, Some("https://custom.dev:9000"));
    }

    #[test]
    fn compiles_expo_splash_storyboard_and_preserves_launch_key() {
        let dir = TempDir::new().unwrap();
        let (proj, app_ios, rn_manifest, js_bundle) = create_resource_fixture(dir.path());
        fs::write(
            app_ios.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>$(EXECUTABLE_NAME)</string>
  <key>UILaunchStoryboardName</key><string>SplashScreen</string>
</dict></plist>"#,
        )
        .unwrap();
        fs::write(
            app_ios.join("SplashScreen.storyboard"),
            r#"<document initialViewController="splash-controller"><scenes><scene><objects>
  <viewController id="splash-controller"><view key="view" id="splash-view"><rect key="frame" x="0.0" y="0.0" width="393" height="852"/></view></viewController>
</objects></scene></scenes></document>"#,
        )
        .unwrap();

        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let req = ResourceStageRequest {
            project_dir: &proj,
            app_ios_src: &app_ios,
            app_name: "DemoApp",
            bundle_id: "dev.stackflip.demo",
            js_bundle_path: &js_bundle,
            bundle_assets_dir: &dir.path().join("bundle-assets"),
            js_entry_path: None,
            expo_updates_root: None,
            expo_public_config: None,
            rn_manifest: &rn_manifest,
            node_bin: Path::new("node"),
            metro_port: 8081,
            packager_host: None,
            is_simulator: false,
            embed_js_bundle: true,
            dev_launcher_autoconnect: false,
            sdk_version: None,
            env: &EnvSnapshot::default(),
        };
        let staged = stage_expo_app_resources(&out_root, &req).unwrap();
        assert!(
            staged
                .entries
                .contains(&"Resources/SplashScreen.storyboardc".to_owned())
        );
        assert!(
            out_root
                .path()
                .join("Resources/SplashScreen.storyboardc/Info.plist")
                .is_file()
        );
        assert!(
            out_root
                .path()
                .join("Resources/SplashScreen.storyboardc/UIViewController-splash-controller.nib")
                .is_file()
        );
        let staged_plist = fs::read_to_string(out_root.path().join("Info.plist")).unwrap();
        assert!(staged_plist.contains("<key>UILaunchStoryboardName</key>"));
        assert!(staged_plist.contains("<string>SplashScreen</string>"));
        assert!(!staged_plist.contains("<key>UILaunchScreen</key>"));
    }

    fn create_xcassets_test_fixture(app_ios: &Path) {
        let cat = app_ios.join("Images.xcassets");
        fs::create_dir_all(cat.join("AppIcon.appiconset")).unwrap();
        fs::create_dir_all(cat.join("SplashScreenLogo.imageset")).unwrap();
        fs::create_dir_all(cat.join("AccentColor.colorset")).unwrap();

        let png = xdev_core::png_codec::encode_png(&xdev_core::png_codec::RgbaImage {
            width: 32,
            height: 32,
            rgba: [15u8, 120, 240, 255].repeat(32 * 32),
            color_space: xdev_core::png_codec::ColorSpaceHint::Srgb,
        })
        .unwrap();
        fs::write(cat.join("AppIcon.appiconset/icon.png"), &png).unwrap();
        fs::write(
            cat.join("AppIcon.appiconset/Contents.json"),
            br#"{"images":[{"idiom":"universal","platform":"ios","size":"1024x1024","filename":"icon.png"}]}"#,
        )
        .unwrap();
        fs::write(cat.join("SplashScreenLogo.imageset/logo@2x.png"), &png).unwrap();
        fs::write(
            cat.join("SplashScreenLogo.imageset/Contents.json"),
            br#"{"images":[{"idiom":"universal","filename":"logo@2x.png","scale":"2x"}]}"#,
        )
        .unwrap();
        fs::write(
            cat.join("AccentColor.colorset/Contents.json"),
            br#"{"colors":[{"idiom":"universal","color":{"color-space":"srgb","components":{"red":"0.1","green":"0.5","blue":"0.9","alpha":"1.0"}}}]}"#,
        )
        .unwrap();
    }

    #[test]
    fn stages_expo_xcassets_into_assets_car_and_info_plist_icons() {
        let dir = TempDir::new().unwrap();
        let (proj, app_ios, rn_manifest, js_bundle) = create_resource_fixture(dir.path());
        create_xcassets_test_fixture(&app_ios);

        let cfg = serde_json::json!({ "icon": "icon.png" });
        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let req = ResourceStageRequest {
            project_dir: &proj,
            app_ios_src: &app_ios,
            app_name: "DemoApp",
            bundle_id: "dev.stackflip.demo",
            js_bundle_path: &js_bundle,
            bundle_assets_dir: &dir.path().join("bundle-assets"),
            js_entry_path: None,
            expo_updates_root: None,
            expo_public_config: Some(&cfg),
            rn_manifest: &rn_manifest,
            node_bin: Path::new("node"),
            metro_port: 8081,
            packager_host: None,
            is_simulator: true,
            embed_js_bundle: false,
            dev_launcher_autoconnect: false,
            sdk_version: None,
            env: &EnvSnapshot::default(),
        };
        let staged = stage_expo_app_resources(&out_root, &req).unwrap();
        assert!(staged.entries.contains(&"Resources/Assets.car".to_owned()));
        assert!(staged.icon_path.is_none());
        assert!(!out_root.path().join(".actool-stage").exists());

        let car_path = out_root.path().join("Resources/Assets.car");
        let car_bytes = fs::read(&car_path).unwrap();
        assert!(xdev_core::car::validate_car_bytes(&car_bytes).is_ok());
        assert!(
            out_root
                .path()
                .join("Resources/AppIcon60x60@2x.png")
                .is_file()
        );
        let ipad_icon = out_root.path().join("Resources/AppIcon76x76@2x~ipad.png");
        assert!(ipad_icon.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&car_path).unwrap().permissions().mode() & 0o777,
                0o644
            );
            assert_eq!(
                fs::metadata(&ipad_icon).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }

        let staged_plist = fs::read_to_string(out_root.path().join("Info.plist")).unwrap();
        assert!(staged_plist.contains("<key>CFBundleIcons</key>"));
        assert!(staged_plist.contains("<key>NSAccentColorName</key>"));
    }

    /// Stages an app whose catalog holds only an SVG and a PDF image.
    fn stage_app_with_vector_images(dir: &Path, env: &EnvSnapshot) -> StagedResources {
        let (proj, app_ios, rn_manifest, js_bundle) = create_resource_fixture(dir);
        let catalog = app_ios.join("Images.xcassets");
        write_vector_imageset(&catalog, "Logo", "svg").unwrap();
        write_vector_imageset(&catalog, "Badge", "pdf").unwrap();
        let out_root = SafeOutputRoot::open_or_create(&dir.join("out")).unwrap();
        let req = ResourceStageRequest {
            project_dir: &proj,
            app_ios_src: &app_ios,
            app_name: "DemoApp",
            bundle_id: "dev.stackflip.demo",
            js_bundle_path: &js_bundle,
            bundle_assets_dir: &dir.join("bundle-assets"),
            js_entry_path: None,
            expo_updates_root: None,
            expo_public_config: None,
            rn_manifest: &rn_manifest,
            node_bin: Path::new("node"),
            metro_port: 8081,
            packager_host: None,
            is_simulator: false,
            embed_js_bundle: false,
            dev_launcher_autoconnect: false,
            sdk_version: None,
            env,
        };
        let staged = stage_expo_app_resources(&out_root, &req).unwrap();
        assert!(!out_root.path().join(".actool-stage").exists());
        staged
    }

    #[test]
    fn compiles_svg_and_pdf_images_into_the_app_assets_car() {
        let dir = TempDir::new().unwrap();
        let env = mock_rasterizer_env(dir.path(), &["rsvg-convert", "pdftoppm"]).unwrap();
        let staged = stage_app_with_vector_images(dir.path(), &env);
        assert!(staged.entries.contains(&"Resources/Assets.car".to_owned()));
        let car = fs::read(dir.path().join("out/Resources/Assets.car")).unwrap();
        let summary = xdev_core::car::validate_car_bytes(&car).unwrap();
        // Two images at three scales each.
        assert_eq!((summary.facets, summary.renditions), (2, 6));
    }

    #[test]
    fn stages_the_app_without_vector_images_when_no_converter_is_installed() {
        let dir = TempDir::new().unwrap();
        let env = mock_rasterizer_env(dir.path(), &[]).unwrap();
        let staged = stage_app_with_vector_images(dir.path(), &env);
        assert!(!staged.entries.contains(&"Resources/Assets.car".to_owned()));
        assert!(staged.entries.contains(&"Resources/Inter.ttf".to_owned()));
    }

    const SAMPLE_RESOURCES_PBXPROJ: &str = r#"// !$*UTF8*$!
{
  objects = {
    BF_PRIV = { isa = PBXBuildFile; fileRef = REF_PRIV; };
    BF_FONT = { isa = PBXBuildFile; fileRef = REF_FONT; };
    BF_SND = { isa = PBXBuildFile; fileRef = REF_SND; };
    BF_XC = { isa = PBXBuildFile; fileRef = REF_XC; };
    BF_SB = { isa = PBXBuildFile; fileRef = REF_SB; };
    BF_EXPO = { isa = PBXBuildFile; fileRef = REF_EXPO; };
    BF_OUT = { isa = PBXBuildFile; fileRef = REF_OUT; };
    BF_TEST = { isa = PBXBuildFile; fileRef = REF_TEST; };

    REF_PRIV = { isa = PBXFileReference; path = DemoApp/PrivacyInfo.xcprivacy; sourceTree = "<group>"; };
    REF_FONT = { isa = PBXFileReference; path = ../assets/icomoon.ttf; sourceTree = "<group>"; };
    REF_SND = { isa = PBXFileReference; path = DemoApp/notification.wav; sourceTree = "<group>"; };
    REF_XC = { isa = PBXFileReference; path = DemoApp/Images.xcassets; sourceTree = "<group>"; };
    REF_SB = { isa = PBXFileReference; path = DemoApp/SplashScreen.storyboard; sourceTree = "<group>"; };
    REF_EXPO = { isa = PBXFileReference; path = DemoApp/Supporting/Expo.plist; sourceTree = "<group>"; };
    REF_OUT = { isa = PBXFileReference; path = ../../outside.txt; sourceTree = "<group>"; };
    REF_TEST = { isa = PBXFileReference; path = DemoAppTests/test_only.txt; sourceTree = "<group>"; };

    RES_APP = { isa = PBXResourcesBuildPhase; files = (BF_PRIV, BF_FONT, BF_SND, BF_XC, BF_SB, BF_EXPO, BF_OUT); };
    RES_TEST = { isa = PBXResourcesBuildPhase; files = (BF_TEST); };
    APP = {
      isa = PBXNativeTarget;
      buildConfigurationList = ALIST;
      buildPhases = (RES_APP);
      name = DemoApp;
      productType = "com.apple.product-type.application";
    };
    TESTS = {
      isa = PBXNativeTarget;
      buildConfigurationList = TLIST;
      buildPhases = (RES_TEST);
      name = DemoAppTests;
      productType = "com.apple.product-type.bundle.unit-test";
    };
    ALIST = { isa = XCConfigurationList; buildConfigurations = (ADBG); };
    TLIST = { isa = XCConfigurationList; buildConfigurations = (TDBG); };
    ADBG = { isa = XCBuildConfiguration; buildSettings = { INFOPLIST_FILE = "DemoApp/Info.plist"; }; name = Debug; };
    TDBG = { isa = XCBuildConfiguration; buildSettings = { PRODUCT_BUNDLE_IDENTIFIER = "dev.stackflip.tests"; }; name = Debug; };
  };
}"#;

    #[test]
    #[cfg(unix)]
    fn stages_resource_folders_without_following_links_or_copying_hidden_files() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("project");
        let ios = project.join("ios");
        let src = project.join("Share/src");
        fs::create_dir_all(&ios).unwrap();
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("nested/page.js"), b"script").unwrap();
        fs::write(src.join(".env"), b"hidden").unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, b"private").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path(), src.join("cycle")).unwrap();
        let out = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let res = out.path().join("Resources");
        assert!(
            stage_one_pbxproj_resource(
                &out,
                &res,
                &ios,
                &ios,
                &project.canonicalize().unwrap(),
                "../Share/src",
            )
            .unwrap()
        );
        assert_eq!(fs::read(res.join("src/nested/page.js")).unwrap(), b"script");
        assert_eq!(fs::read_dir(res.join("src")).unwrap().count(), 1);
    }

    #[test]
    fn stages_pbxproj_app_resources_and_skips_test_targets_and_escapes() {
        let dir = TempDir::new().unwrap();
        let (proj, app_ios, rn_manifest, js_bundle) = create_resource_fixture(dir.path());
        fs::write(app_ios.join("PrivacyInfo.xcprivacy"), b"<privacy/>").unwrap();
        fs::write(app_ios.join("notification.wav"), b"RIFFWAVE").unwrap();
        fs::write(proj.join("assets/icomoon.ttf"), b"icomoon").unwrap();
        fs::write(dir.path().join("outside.txt"), b"secret").unwrap();
        fs::create_dir_all(proj.join("ios/DemoAppTests")).unwrap();
        fs::write(proj.join("ios/DemoAppTests/test_only.txt"), b"testonly").unwrap();
        fs::create_dir_all(app_ios.join("Images.xcassets")).unwrap();
        fs::write(
            app_ios.join("SplashScreen.storyboard"),
            r#"<document initialViewController="s"><scenes><scene><objects><viewController id="s"><view key="view" id="v"/></viewController></objects></scene></scenes></document>"#,
        )
        .unwrap();

        let pbx_dir = proj.join("ios/DemoApp.xcodeproj");
        fs::create_dir_all(&pbx_dir).unwrap();
        fs::write(pbx_dir.join("project.pbxproj"), SAMPLE_RESOURCES_PBXPROJ).unwrap();

        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let req = ResourceStageRequest {
            project_dir: &proj,
            app_ios_src: &app_ios,
            app_name: "DemoApp",
            bundle_id: "dev.stackflip.demo",
            js_bundle_path: &js_bundle,
            bundle_assets_dir: &dir.path().join("bundle-assets"),
            js_entry_path: None,
            expo_updates_root: None,
            expo_public_config: None,
            rn_manifest: &rn_manifest,
            node_bin: Path::new("node"),
            metro_port: 8081,
            packager_host: None,
            is_simulator: false,
            embed_js_bundle: true,
            dev_launcher_autoconnect: false,
            sdk_version: None,
            env: &EnvSnapshot::default(),
        };
        let staged = stage_expo_app_resources(&out_root, &req).unwrap();
        assert!(
            staged
                .entries
                .contains(&"Resources/PrivacyInfo.xcprivacy".to_owned())
        );
        assert!(staged.entries.contains(&"Resources/icomoon.ttf".to_owned()));
        assert!(
            staged
                .entries
                .contains(&"Resources/notification.wav".to_owned())
        );
        assert!(!out_root.path().join("Resources/outside.txt").exists());
        assert!(!out_root.path().join("Resources/test_only.txt").exists());
        assert!(!out_root.path().join("Resources/Images.xcassets").exists());
        assert!(
            !out_root
                .path()
                .join("Resources/SplashScreen.storyboard")
                .exists()
        );
    }

    #[test]
    fn stages_ui_app_fonts_from_assets_root_and_ios_fallback() {
        let dir = TempDir::new().unwrap();
        let (proj, app_ios, rn_manifest, js_bundle) = create_resource_fixture(dir.path());
        fs::write(proj.join("assets/icomoon.ttf"), b"icomoon").unwrap();
        fs::write(app_ios.join("Custom.otf"), b"custom-otf").unwrap();
        fs::create_dir_all(proj.join("ios/Pods")).unwrap();
        fs::write(proj.join("ios/Pods/Ignored.ttf"), b"pods-ignored").unwrap();
        fs::write(
            app_ios.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>$(EXECUTABLE_NAME)</string>
  <key>UIAppFonts</key><array>
    <string>Inter.ttf</string>
    <string>icomoon.ttf</string>
    <string>Custom.otf</string>
    <string>Ignored.ttf</string>
  </array>
</dict></plist>"#,
        )
        .unwrap();

        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let req = ResourceStageRequest {
            project_dir: &proj,
            app_ios_src: &app_ios,
            app_name: "DemoApp",
            bundle_id: "dev.stackflip.demo",
            js_bundle_path: &js_bundle,
            bundle_assets_dir: &dir.path().join("bundle-assets"),
            js_entry_path: None,
            expo_updates_root: None,
            expo_public_config: None,
            rn_manifest: &rn_manifest,
            node_bin: Path::new("node"),
            metro_port: 8081,
            packager_host: None,
            is_simulator: false,
            embed_js_bundle: true,
            dev_launcher_autoconnect: false,
            sdk_version: None,
            env: &EnvSnapshot::default(),
        };
        let staged = stage_expo_app_resources(&out_root, &req).unwrap();
        assert!(staged.entries.contains(&"Resources/Inter.ttf".to_owned()));
        assert!(staged.entries.contains(&"Resources/icomoon.ttf".to_owned()));
        assert!(staged.entries.contains(&"Resources/Custom.otf".to_owned()));
        assert!(!staged.entries.contains(&"Resources/Ignored.ttf".to_owned()));
        assert!(!out_root.path().join("Resources/Ignored.ttf").exists());
    }

    fn assert_merged_bundle_icons_family(
        root: &plist::Dictionary,
        key: &str,
        expected_files: &[&str],
        expect_prerendered: Option<bool>,
    ) {
        let icons = root.get(key).unwrap().as_dictionary().unwrap();
        let primary = icons
            .get("CFBundlePrimaryIcon")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(
            primary
                .get("CFBundleIconName")
                .and_then(plist::Value::as_string),
            Some("AppIcon")
        );
        assert_eq!(
            primary
                .get("UIPrerenderedIcon")
                .and_then(plist::Value::as_boolean),
            expect_prerendered
        );
        let files: Vec<&str> = primary
            .get("CFBundleIconFiles")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(plist::Value::as_string)
            .collect();
        assert_eq!(files, expected_files);
        assert!(
            icons
                .get("CFBundleAlternateIcons")
                .and_then(plist::Value::as_dictionary)
                .is_some_and(|alt| alt.contains_key("core_aurora"))
        );
    }

    #[test]
    fn merges_actool_primary_icon_into_existing_bundle_icons_preserving_alternates() {
        let dir = TempDir::new().unwrap();
        let partial_path = dir.path().join("partial.plist");
        fs::write(
            &partial_path,
            br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>NSAccentColorName</key><string>Brand</string>
  <key>CFBundleIcons</key><dict>
    <key>CFBundlePrimaryIcon</key><dict>
      <key>CFBundleIconFiles</key><array><string>AppIcon60x60</string></array>
      <key>CFBundleIconName</key><string>AppIcon</string>
    </dict>
  </dict>
  <key>CFBundleIcons~ipad</key><dict>
    <key>CFBundlePrimaryIcon</key><dict>
      <key>CFBundleIconFiles</key><array><string>AppIcon60x60</string><string>AppIcon76x76</string></array>
      <key>CFBundleIconName</key><string>AppIcon</string>
    </dict>
  </dict>
</dict></plist>"#,
        )
        .unwrap();

        let mut prepared = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>NSAccentColorName</key><string>UserAccent</string>
  <key>CFBundleIcons</key><dict>
    <key>CFBundlePrimaryIcon</key><dict>
      <key>CFBundleIconFiles</key><array><string>AppIcon</string></array>
      <key>UIPrerenderedIcon</key><true/>
    </dict>
    <key>CFBundleAlternateIcons</key><dict>
      <key>core_aurora</key><dict>
        <key>CFBundleIconFiles</key><array><string>core_aurora-Icon-60x60</string></array>
      </dict>
    </dict>
  </dict>
  <key>CFBundleIcons~ipad</key><dict>
    <key>CFBundlePrimaryIcon</key><dict>
      <key>CFBundleIconFiles</key><array><string>AppIcon</string></array>
    </dict>
    <key>CFBundleAlternateIcons</key><dict>
      <key>core_aurora</key><dict>
        <key>CFBundleIconFiles</key><array><string>core_aurora-Icon-60x60</string></array>
      </dict>
    </dict>
  </dict>
</dict></plist>"#
            .to_vec();

        merge_partial_info_plist(&partial_path, &mut prepared).unwrap();
        let parsed = plist::from_bytes::<plist::Value>(&prepared).unwrap();
        let root = parsed.as_dictionary().unwrap();
        assert_eq!(
            root.get("NSAccentColorName")
                .and_then(plist::Value::as_string),
            Some("UserAccent")
        );
        assert_merged_bundle_icons_family(root, "CFBundleIcons", &["AppIcon60x60"], Some(true));
        assert_merged_bundle_icons_family(
            root,
            "CFBundleIcons~ipad",
            &["AppIcon60x60", "AppIcon76x76"],
            None,
        );
    }
}
