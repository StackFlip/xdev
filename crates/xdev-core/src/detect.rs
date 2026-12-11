//! Pure filesystem project detection for Expo, bare React Native, NitroUI, and SwiftPM projects.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::ecosystem::{
    EcosystemTools, RustIosFramework, check_bazel_rules_apple_unsupported, inspect_ecosystem_tools,
};
use crate::error::{ErrorCode, XdevError};
use crate::model::{HostPlatform, NativeCapabilities, ProjectKind, ProjectLayout, ProjectSummary};

/// Upper bound for reading `package.json` (1 MiB) so malformed inputs cannot exhaust memory.
pub const PACKAGE_JSON_BYTES_MAX: u64 = 1_048_576;

/// Explicit Expo dynamic/TypeScript config filenames.
const EXPO_DYNAMIC_CONFIG_FILES: [&str; 4] = [
    "app.config.js",
    "app.config.ts",
    "app.config.cjs",
    "app.config.mjs",
];

/// Canonical NitroUI npm packages ordered by preference when extracting the framework version.
const NITRO_UI_PACKAGES: [&str; 3] = ["nitro-ui-renderer", "nitro-ui-cli", "nitro-ui-core"];

#[derive(Debug, serde::Deserialize)]
struct PackageManifest {
    name: Option<String>,
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
    #[serde(default, rename = "devDependencies")]
    dev_dependencies: BTreeMap<String, String>,
}

impl PackageManifest {
    fn dependency_version(&self, name: &str) -> Option<&str> {
        self.dependencies
            .get(name)
            .or_else(|| self.dev_dependencies.get(name))
            .map(String::as_str)
    }
}

/// Inspects `project_dir` and classifies the project without reading ambient process globals.
///
/// # Errors
///
/// Returns [`XdevError`] when `project_dir` does not exist, is not a directory, contains an
/// unreadable, oversized, or malformed `package.json`, or matches no supported project kind.
pub fn detect_project(project_dir: &Path, host: HostPlatform) -> Result<ProjectSummary, XdevError> {
    if !project_dir.exists() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "project directory does not exist: {}",
                project_dir.display()
            ),
        )
        .with_hint("pass an existing Expo, React Native, NitroUI, or SwiftPM project directory"));
    }
    if !project_dir.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("project path is not a directory: {}", project_dir.display()),
        ));
    }

    let layout = inspect_layout(project_dir);
    let has_package_swift = project_dir.join("Package.swift").is_file();
    let has_nitro_dir = project_dir.join(".nitro").is_dir();
    let package_json_path = project_dir.join("package.json");

    if package_json_path.is_file() {
        let manifest = read_package_manifest(&package_json_path)?;
        let tools = inspect_ecosystem_tools(project_dir)?;
        return summarize_js_project(
            project_dir,
            &manifest,
            layout,
            has_package_swift,
            has_nitro_dir,
            tools,
            host,
        );
    }

    let tools = inspect_ecosystem_tools(project_dir)?;
    let kind = detect_non_js_kind(project_dir, &tools, has_package_swift)?;
    let ecosystem = (!tools.is_empty()).then_some(tools);

    Ok(ProjectSummary {
        project_dir: project_dir.to_path_buf(),
        kind,
        package_name: None,
        expo_version: None,
        react_native_version: None,
        nitro_ui_version: None,
        layout,
        capabilities: NativeCapabilities {
            has_expo_dev_client: false,
            has_expo_updates: false,
            has_nitro_modules: false,
        },
        has_package_swift,
        has_nitro_dir,
        recommended_backend: host.recommended_backend(),
        ecosystem,
    })
}

fn detect_non_js_kind(
    project_dir: &Path,
    tools: &EcosystemTools,
    has_package_swift: bool,
) -> Result<ProjectKind, XdevError> {
    if tools.flutter_pubspec.is_some() {
        return Ok(ProjectKind::Flutter);
    }
    if tools.kmp_gradle.is_some() {
        return Ok(ProjectKind::KotlinMultiplatform);
    }
    if tools.dotnet_csproj.is_some() {
        return Ok(ProjectKind::DotnetIos);
    }
    if tools.rust_framework.is_some() {
        return Ok(ProjectKind::RustIos);
    }
    if !tools.xcworkspace_paths.is_empty()
        || !tools.xcodeproj_paths.is_empty()
        || tools.tuist_manifest.is_some()
        || tools.xcodegen_spec.is_some()
    {
        return Ok(ProjectKind::XcodeProject);
    }
    if has_package_swift {
        return Ok(ProjectKind::SwiftPackage);
    }
    check_bazel_rules_apple_unsupported(project_dir)?;

    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "no Expo, React Native, NitroUI, SwiftPM, Xcode, Flutter, KMP, Rust, or .NET project found in {}",
            project_dir.display()
        ),
    )
    .with_hint(
        "expected package.json, Package.swift, .xcodeproj/.xcworkspace, pubspec.yaml, KMP Gradle, Cargo.toml, or net*-ios .csproj",
    ))
}

fn inspect_layout(project_dir: &Path) -> ProjectLayout {
    let ios_dir = project_dir.join("ios");
    let has_ios_dir = ios_dir.is_dir();
    let has_podfile = ios_dir.join("Podfile").is_file();
    let has_app_config = project_dir.join("app.json").is_file()
        || EXPO_DYNAMIC_CONFIG_FILES
            .iter()
            .any(|name| project_dir.join(name).is_file());
    ProjectLayout {
        has_ios_dir,
        has_podfile,
        has_app_config,
    }
}

fn has_expo_app_config(project_dir: &Path) -> bool {
    if EXPO_DYNAMIC_CONFIG_FILES
        .iter()
        .any(|name| project_dir.join(name).is_file())
    {
        return true;
    }
    let app_json = project_dir.join("app.json");
    let Ok(file) = File::open(&app_json) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file
        .take(PACKAGE_JSON_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .is_ok_and(|val| val.as_object().is_some_and(|obj| obj.contains_key("expo")))
}

fn read_package_manifest(path: &Path) -> Result<PackageManifest, XdevError> {
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let metadata = file.metadata().map_err(|err| XdevError::io(path, &err))?;
    if metadata.len() > PACKAGE_JSON_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "package.json exceeds {PACKAGE_JSON_BYTES_MAX} bytes ({} bytes): {}",
                metadata.len(),
                path.display()
            ),
        ));
    }

    let mut bytes = Vec::new();
    let read_limit = PACKAGE_JSON_BYTES_MAX.saturating_add(1);
    file.take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|err| XdevError::io(path, &err))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > PACKAGE_JSON_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "package.json exceeded {PACKAGE_JSON_BYTES_MAX} bytes while reading: {}",
                path.display()
            ),
        ));
    }

    serde_json::from_slice(&bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid JSON in {}: {err}", path.display()),
        )
    })
}

fn summarize_js_project(
    project_dir: &Path,
    manifest: &PackageManifest,
    layout: ProjectLayout,
    has_package_swift: bool,
    has_nitro_dir: bool,
    tools: EcosystemTools,
    host: HostPlatform,
) -> Result<ProjectSummary, XdevError> {
    let expo_version = manifest.dependency_version("expo").map(str::to_owned);
    let react_native_version = manifest
        .dependency_version("react-native")
        .map(str::to_owned);
    let nitro_ui_version = NITRO_UI_PACKAGES
        .iter()
        .find_map(|pkg| manifest.dependency_version(pkg))
        .map(str::to_owned);

    // Check NitroUI before Expo because NitroUI projects also ship `app.json`.
    let kind = classify_js_or_hybrid_kind(
        project_dir,
        nitro_ui_version.as_deref(),
        expo_version.as_deref(),
        react_native_version.as_deref(),
        &tools,
        has_package_swift,
    )?;

    let capabilities = NativeCapabilities {
        has_expo_dev_client: manifest.dependency_version("expo-dev-client").is_some(),
        has_expo_updates: manifest.dependency_version("expo-updates").is_some(),
        has_nitro_modules: manifest
            .dependency_version("react-native-nitro-modules")
            .is_some(),
    };

    Ok(ProjectSummary {
        project_dir: project_dir.to_path_buf(),
        kind,
        package_name: manifest.name.clone(),
        expo_version,
        react_native_version,
        nitro_ui_version,
        layout,
        capabilities,
        has_package_swift,
        has_nitro_dir,
        recommended_backend: host.recommended_backend(),
        ecosystem: (!tools.is_empty()).then_some(tools),
    })
}

fn classify_js_or_hybrid_kind(
    project_dir: &Path,
    nitro_ui_version: Option<&str>,
    expo_version: Option<&str>,
    react_native_version: Option<&str>,
    tools: &EcosystemTools,
    has_package_swift: bool,
) -> Result<ProjectKind, XdevError> {
    let has_tauri_hybrid = tools.rust_framework == Some(RustIosFramework::Tauri)
        && (project_dir.join("src-tauri/tauri.conf.json").is_file()
            || project_dir.join("tauri.conf.json").is_file());
    if nitro_ui_version.is_some() {
        return Ok(ProjectKind::NitroUi);
    }
    if expo_version.is_some() || has_expo_app_config(project_dir) {
        return Ok(ProjectKind::Expo);
    }
    if react_native_version.is_some() {
        return Ok(ProjectKind::BareReactNative);
    }
    if has_tauri_hybrid {
        return Ok(ProjectKind::RustIos);
    }
    if tools.flutter_pubspec.is_some() {
        return Ok(ProjectKind::Flutter);
    }
    if tools.kmp_gradle.is_some() {
        return Ok(ProjectKind::KotlinMultiplatform);
    }
    if tools.dotnet_csproj.is_some() {
        return Ok(ProjectKind::DotnetIos);
    }
    if tools.rust_framework.is_some() {
        return Ok(ProjectKind::RustIos);
    }
    if !tools.xcworkspace_paths.is_empty()
        || !tools.xcodeproj_paths.is_empty()
        || tools.tuist_manifest.is_some()
        || tools.xcodegen_spec.is_some()
    {
        return Ok(ProjectKind::XcodeProject);
    }
    if has_package_swift {
        return Ok(ProjectKind::SwiftPackage);
    }
    check_bazel_rules_apple_unsupported(project_dir)?;
    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "package.json in {} does not declare expo, react-native, or nitro-ui",
            project_dir.display()
        ),
    )
    .with_hint("run inside an Expo, React Native, or NitroUI app package directory"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;
    use crate::model::ExecutionBackend;

    #[test]
    fn detects_expo_project_with_native_capabilities() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{
                "name": "@medmate/mobile",
                "dependencies": {
                    "expo": "~58.0.26",
                    "react-native": "0.88.1",
                    "expo-dev-client": "~58.0.0",
                    "expo-updates": "~58.0.0"
                }
            }"#,
        )
        .unwrap();
        fs::create_dir(dir.path().join("ios")).unwrap();
        fs::write(dir.path().join("ios/Podfile"), "platform :ios, '16.4'\n").unwrap();
        fs::write(dir.path().join("app.config.js"), "module.exports = {};\n").unwrap();

        let summary = detect_project(dir.path(), HostPlatform::Linux).unwrap();
        assert_eq!(summary.kind, ProjectKind::Expo);
        assert_eq!(summary.package_name.as_deref(), Some("@medmate/mobile"));
        assert_eq!(summary.expo_version.as_deref(), Some("~58.0.26"));
        assert_eq!(summary.react_native_version.as_deref(), Some("0.88.1"));
        assert!(summary.layout.has_ios_dir);
        assert!(summary.layout.has_podfile);
        assert!(summary.layout.has_app_config);
        assert!(summary.capabilities.has_expo_dev_client);
        assert!(summary.capabilities.has_expo_updates);
        assert!(!summary.capabilities.has_nitro_modules);
        assert_eq!(summary.recommended_backend, ExecutionBackend::LinuxNative);
    }

    #[test]
    fn detects_bare_react_native_with_nitro_on_macos() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{
                "name": "bare-nitro-app",
                "dependencies": {
                    "react-native": "0.86.2",
                    "react-native-nitro-modules": "0.37.1"
                }
            }"#,
        )
        .unwrap();

        let summary = detect_project(dir.path(), HostPlatform::MacOs).unwrap();
        assert_eq!(summary.kind, ProjectKind::BareReactNative);
        assert!(summary.capabilities.has_nitro_modules);
        assert_eq!(
            summary.recommended_backend,
            ExecutionBackend::MacOsPassthrough
        );
    }

    #[test]
    fn detects_bare_react_native_even_with_stock_app_json() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{
                "name": "stock-bare-rn",
                "dependencies": {
                    "react-native": "0.88.1"
                }
            }"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("app.json"),
            r#"{"name": "StockBareApp", "displayName": "StockBareApp"}"#,
        )
        .unwrap();
        fs::create_dir(dir.path().join("ios")).unwrap();

        let summary = detect_project(dir.path(), HostPlatform::Linux).unwrap();
        assert_eq!(summary.kind, ProjectKind::BareReactNative);
        assert!(summary.layout.has_app_config);
    }

    #[test]
    fn detects_nitro_ui_project_even_when_app_json_is_present() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{
                "name": "my-nitro-ui-app",
                "dependencies": {
                    "react": "19.0.0",
                    "nitro-ui-renderer": "0.1.0",
                    "nitro-ui-core": "0.1.0"
                },
                "devDependencies": {
                    "nitro-ui-cli": "0.1.0"
                }
            }"#,
        )
        .unwrap();
        fs::write(dir.path().join("app.json"), r#"{"name": "MyNitroApp"}"#).unwrap();
        fs::create_dir(dir.path().join("ios")).unwrap();
        fs::create_dir(dir.path().join(".nitro")).unwrap();

        let summary = detect_project(dir.path(), HostPlatform::Linux).unwrap();
        assert_eq!(summary.kind, ProjectKind::NitroUi);
        assert_eq!(summary.nitro_ui_version.as_deref(), Some("0.1.0"));
        assert_eq!(summary.expo_version, None);
        assert_eq!(summary.react_native_version, None);
        assert!(summary.layout.has_ios_dir);
        assert!(summary.layout.has_app_config);
        assert!(!summary.layout.has_podfile);
        assert!(summary.has_nitro_dir);
        assert_eq!(summary.recommended_backend, ExecutionBackend::LinuxNative);
    }

    #[test]
    fn detects_swift_package_without_package_json() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("Package.swift"),
            "// swift-tools-version: 6.0\n",
        )
        .unwrap();

        let summary = detect_project(dir.path(), HostPlatform::Linux).unwrap();
        assert_eq!(summary.kind, ProjectKind::SwiftPackage);
        assert!(summary.has_package_swift);
    }

    #[test]
    fn rejects_empty_directory() {
        let dir = TempDir::new().unwrap();
        let err = detect_project(dir.path(), HostPlatform::Linux).unwrap_err();
        assert_eq!(err.code(), ErrorCode::ProjectNotFound);
    }

    #[test]
    fn rejects_non_mobile_node_package() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name": "plain-web", "dependencies": {"react": "19.0.0"}}"#,
        )
        .unwrap();

        let err = detect_project(dir.path(), HostPlatform::Linux).unwrap_err();
        assert_eq!(err.code(), ErrorCode::ProjectNotFound);
    }

    #[test]
    fn rejects_malformed_package_json() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("package.json"), "{ not valid json").unwrap();

        let err = detect_project(dir.path(), HostPlatform::Linux).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);
    }

    #[test]
    fn rejects_oversized_package_json() {
        let dir = TempDir::new().unwrap();
        let oversized = " ".repeat(usize::try_from(PACKAGE_JSON_BYTES_MAX + 16).unwrap());
        fs::write(dir.path().join("package.json"), oversized).unwrap();

        let err = detect_project(dir.path(), HostPlatform::Linux).unwrap_err();
        assert_eq!(err.code(), ErrorCode::ManifestTooLarge);
    }

    #[test]
    fn rejects_missing_directory_and_file_path() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does-not-exist");
        let err_missing = detect_project(&missing, HostPlatform::Linux).unwrap_err();
        assert_eq!(err_missing.code(), ErrorCode::ProjectNotFound);

        let regular_file = dir.path().join("README.md");
        fs::write(&regular_file, "hello").unwrap();
        let err_file = detect_project(&regular_file, HostPlatform::Linux).unwrap_err();
        assert_eq!(err_file.code(), ErrorCode::ProjectNotFound);
    }

    #[test]
    fn detects_pre_generation_tuist_and_xcodegen_projects() {
        let dir = TempDir::new().unwrap();

        let tuist_dir = dir.path().join("tuist_app");
        fs::create_dir_all(tuist_dir.join("fastlane")).unwrap();
        fs::write(
            tuist_dir.join("Project.swift"),
            "import ProjectDescription\n",
        )
        .unwrap();
        fs::write(tuist_dir.join("fastlane/Fastfile"), "lane :beta do\nend\n").unwrap();
        let tuist = detect_project(&tuist_dir, HostPlatform::Linux).unwrap();
        assert_eq!(tuist.kind, ProjectKind::XcodeProject);
        let tuist_eco = tuist.ecosystem.unwrap();
        assert!(tuist_eco.tuist_manifest.is_some());
        assert!(tuist_eco.has_fastlane);
        assert!(tuist_eco.xcodegen_spec.is_none());

        let xg_dir = dir.path().join("xcodegen_app");
        fs::create_dir_all(&xg_dir).unwrap();
        fs::write(xg_dir.join("project-ios.yml"), "name: Demo\n").unwrap();
        fs::write(
            xg_dir.join("Package.swift"),
            "// swift-tools-version: 6.0\n",
        )
        .unwrap();
        let xg = detect_project(&xg_dir, HostPlatform::Linux).unwrap();
        assert_eq!(xg.kind, ProjectKind::XcodeProject);
        let xg_eco = xg.ecosystem.unwrap();
        assert!(xg_eco.xcodegen_spec.is_some());
        assert!(xg_eco.tuist_manifest.is_none());
    }
}
