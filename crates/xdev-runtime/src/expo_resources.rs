//! Expo app resource staging strictly inside [`SafeOutputRoot`] (ADR-002).
//!
//! Stages `Info.plist` (with recursive Xcode `$(VAR)` expansion, `UIDeviceFamily`, and Linux
//! `UILaunchScreen`), `main.jsbundle`, `assets/`, `UIAppFonts`, `Expo.plist`,
//! `EXConstants.bundle`, `EXUpdates.bundle`, `RNSVGFilters.bundle`, `ip.txt`, and `iconPath`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::autolinking::RnAutolinkingManifest;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::plist_util::{build_bundle_info_plist, prepare_ios_info_plist};

use crate::toolchain::child_stderr_stdio;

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
    /// App target name (for example `MedMate`).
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
    let prepared_plist = prepare_ios_info_plist(&raw_plist, &vars, &device_family)?;
    app_root.write_if_changed(&app_root.path().join("Info.plist"), &prepared_plist)?;

    let res_dir = app_root.path().join("Resources");
    fs::create_dir_all(&res_dir).map_err(|err| XdevError::io(&res_dir, &err))?;

    stage_core_bundle_files(app_root, &res_dir, req)?;
    stage_ui_app_fonts(app_root, &res_dir, req.project_dir, &prepared_plist)?;
    stage_ex_constants_bundle(app_root, &res_dir, req.expo_public_config)?;
    stage_ex_updates_bundle(app_root, &res_dir, req)?;
    stage_rnsvg_filters_bundle(app_root, &res_dir, req.rn_manifest, req.is_simulator)?;

    let entries = list_staged_resource_entries(&res_dir)?;
    let icon_path = resolve_icon_path(req.project_dir, req.expo_public_config);
    Ok(StagedResources { entries, icon_path })
}

fn stage_core_bundle_files(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    req: &ResourceStageRequest<'_>,
) -> Result<(), XdevError> {
    let bundle_dst = res_dir.join("main.jsbundle");
    let assets_dst = res_dir.join("assets");
    if req.embed_js_bundle {
        if req.js_bundle_path.is_file() {
            let js_bytes = fs::read(req.js_bundle_path)
                .map_err(|err| XdevError::io(req.js_bundle_path, &err))?;
            app_root.write_if_changed(&bundle_dst, &js_bytes)?;
        }
        let exported_assets = req.bundle_assets_dir.join("assets");
        if exported_assets.is_dir() {
            copy_tree_into_safe_root(app_root, &exported_assets, &assets_dst)?;
        }
    } else {
        if bundle_dst.is_file() {
            fs::remove_file(&bundle_dst).map_err(|err| XdevError::io(&bundle_dst, &err))?;
        }
        if assets_dst.is_dir() {
            fs::remove_dir_all(&assets_dst).map_err(|err| XdevError::io(&assets_dst, &err))?;
        }
    }
    let ip_txt = res_dir.join("ip.txt");
    if let Some(host) = req.packager_host {
        app_root.write_if_changed(&ip_txt, format!("{host}\n").as_bytes())?;
    } else if ip_txt.is_file() {
        fs::remove_file(&ip_txt).map_err(|err| XdevError::io(&ip_txt, &err))?;
    }
    let expo_plist = req.app_ios_src.join("Supporting/Expo.plist");
    if expo_plist.is_file() {
        let bytes = fs::read(&expo_plist).map_err(|err| XdevError::io(&expo_plist, &err))?;
        app_root.write_if_changed(&res_dir.join("Expo.plist"), &bytes)?;
    }
    Ok(())
}

fn stage_ui_app_fonts(
    app_root: &SafeOutputRoot,
    res_dir: &Path,
    project_dir: &Path,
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
    let font_files = walk_files_under(&project_dir.join("assets/fonts"))?;
    for font_val in fonts {
        let Some(name) = font_val.as_string() else {
            continue;
        };
        if let Some(found) = font_files
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
        {
            let bytes = fs::read(found).map_err(|err| XdevError::io(found, &err))?;
            app_root.write_if_changed(&res_dir.join(name), &bytes)?;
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
    app_root.write_if_changed(&bundle_dir.join("app.config"), &json)?;
    let info = build_bundle_info_plist("org.expo.EXConstants", "EXConstants", "BNDL", None, None)?;
    app_root.write_if_changed(&bundle_dir.join("Info.plist"), &info)?;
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
    app_root.write_if_changed(&bundle_dir.join("Info.plist"), &info)?;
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
    let sim_files: Vec<&PathBuf> = if is_simulator {
        files
            .iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".iphonesimulator.metallib"))
            })
            .collect()
    } else {
        Vec::new()
    };
    let selected: Vec<&PathBuf> = if sim_files.is_empty() {
        files
            .iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".iphoneos.metallib"))
            })
            .collect()
    } else {
        sim_files
    };

    let bundle_dir = res_dir.join("RNSVGFilters.bundle");
    for path in &selected {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let bytes = fs::read(path).map_err(|err| XdevError::io(path, &err))?;
            app_root.write_if_changed(&bundle_dir.join(name), &bytes)?;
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
        app_root.write_if_changed(&bundle_dir.join("Info.plist"), &info)?;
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

fn list_staged_resource_entries(res_dir: &Path) -> Result<Vec<String>, XdevError> {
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
        app_root.write_if_changed(&dest_dir.join(rel), &bytes)?;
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
        };
        let staged = stage_expo_app_resources(&out_root, &req).unwrap();
        assert!(
            staged
                .entries
                .contains(&"Resources/main.jsbundle".to_owned())
        );
        assert!(staged.entries.contains(&"Resources/Inter.ttf".to_owned()));
        assert!(
            staged
                .entries
                .contains(&"Resources/EXConstants.bundle".to_owned())
        );
        assert!(
            staged
                .entries
                .contains(&"Resources/RNSVGFilters.bundle".to_owned())
        );
        assert!(staged.entries.contains(&"Resources/ip.txt".to_owned()));
        assert!(staged.icon_path.is_some());

        // Live-Metro Debug mode strips stale main.jsbundle while preserving ip.txt & Expo.plist.
        let mut live_req = req;
        live_req.embed_js_bundle = false;
        let live_staged = stage_expo_app_resources(&out_root, &live_req).unwrap();
        assert!(
            !live_staged
                .entries
                .contains(&"Resources/main.jsbundle".to_owned())
        );
        assert!(!out_root.path().join("Resources/main.jsbundle").exists());
        assert!(out_root.path().join("Resources/ip.txt").is_file());
        assert!(out_root.path().join("Resources/Expo.plist").is_file());
    }
}
