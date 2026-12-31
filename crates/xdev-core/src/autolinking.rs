//! Autolinking manifest schemas for Expo Modules and React Native (`expo-modules-autolinking`).
//!
//! Includes the embedded Linux `ExpoModulesProvider.swift` generator script:
//! on Expo SDK 58+ (`platforms/apple/moduleScanner.js`), it invokes `@expo/modules-macros`
//! directly on Linux where upstream skips scanning off macOS; on Expo SDK <= 57, it resolves
//! module configs directly without requiring `moduleScanner`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::error::{ErrorCode, XdevError};

/// Maximum JSON byte size accepted from an autolinking subprocess (16 MiB).
pub const AUTOLINKING_JSON_BYTES_MAX: usize = 16 * 1024 * 1024;

/// Embedded Node `CommonJS` helper generating `ExpoModulesProvider.swift` on Linux for both
/// Expo SDK <= 57 and SDK 58+ (macro scanner when `platforms/apple/moduleScanner.js` exists).
///
/// Usage: `node -e <script> <projectRoot> <targetFile> <package...>`
pub const EXPO_LINUX_PROVIDER_SCRIPT: &str = r"
const { existsSync } = require('node:fs');
const { dirname, join } = require('node:path');
const [projectRoot, targetPath, ...packages] = process.argv.slice(1);
const expoRoot = dirname(require.resolve('expo/package.json', { paths: [projectRoot] }));
const autolinking = dirname(require.resolve('expo-modules-autolinking/package.json', { paths: [expoRoot] }));
const load = (p) => require(join(autolinking, 'build', p));
const { createAutolinkingOptionsLoader } = load('commands/autolinkingOptions');
const { findModulesAsync } = load('autolinking/findModules');
const { generateModulesProviderAsync } = load('autolinking/generatePackageList');
const apple = load('platforms/apple/apple');
const scannerPath = join(autolinking, 'build', 'platforms/apple/moduleScanner.js');
(async () => {
  const loader = createAutolinkingOptionsLoader({ projectRoot, searchPaths: [] });
  const options = await loader.getPlatformOptions('apple');
  const searchResults = await findModulesAsync({ autolinkingOptions: options, appRoot: projectRoot });
  const core = searchResults['expo-modules-core'];
  const extraOutput = { flags: options.flags };
  if (existsSync(scannerPath)) {
    const scanner = load('platforms/apple/moduleScanner');
    const macros = core && scanner.loadModulesScanner(core.path);
    if (!macros) throw new Error('expo-modules-macros scanner is not installed.');
    const roots = scanner.collectPackageRoots(searchResults);
    const output = await scanner.scanExpoModulesAsync(macros, roots);
    if (!output) throw new Error('The @ExpoModule scan failed.');
    extraOutput.scannedModules = typeof scanner.groupScannedPackageClasses === 'function'
      ? scanner.groupScannedPackageClasses(output, roots, 'ios')
      : scanner.groupScannedModules(output, roots, 'ios');
  }
  const include = new Set(packages);
  const modules = [];
  for (const [packageName, revision] of Object.entries(searchResults)) {
    if (!include.has(packageName)) continue;
    const mod = await apple.resolveModuleAsync(packageName, revision, extraOutput);
    if (mod) modules.push({ ...mod, packageVersion: revision.version, packageName: mod.packageName ?? packageName });
  }
  modules.sort((a, b) => a.packageName.localeCompare(b.packageName));
  await generateModulesProviderAsync(modules, {
    platform: 'apple', targetPath, targetName: undefined, entitlementPath: null,
    watchedDirectories: [], inlineModulesTargets: { targets: [] }, appRoot: projectRoot,
    corePath: core ? core.path : undefined,
  });
})().catch((err) => { console.error(err.stack ?? err); process.exit(1); });
";

/// Parsed output of `expo-modules-autolinking resolve --platform apple --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpoAutolinkingManifest {
    /// Resolved Expo native modules.
    #[serde(default)]
    pub modules: Vec<ExpoModuleEntry>,
}

impl ExpoAutolinkingManifest {
    /// Packages whose React Native pod is already built as an Expo module.
    ///
    /// A package can ship an Expo module next to a separate React Native pod (for example
    /// `@react-native-google-signin/google-signin`); that one needs both and is left out here.
    #[must_use]
    pub fn packages_covering_rn(&self, rn: &RnAutolinkingManifest) -> BTreeSet<String> {
        self.modules
            .iter()
            .filter(|module| {
                let rn_pod = rn
                    .dependencies
                    .get(&module.package_name)
                    .and_then(|dep| dep.platforms.ios.as_ref())
                    .and_then(|ios| ios.podspec_path.file_stem())
                    .and_then(|stem| stem.to_str());
                rn_pod.is_none_or(|name| module.pods.iter().any(|pod| pod.pod_name == name))
            })
            .map(|module| module.package_name.clone())
            .collect()
    }
}

/// Swift module class entry supporting both Expo SDK <= 57 strings and SDK 58+ `{ name, class }`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum ExpoModuleClassRef {
    /// Legacy Expo SDK <= 57 plain class name string.
    Name(String),
    /// Expo SDK 58+ structured class entry.
    Structured {
        /// Optional explicit JS module name.
        #[serde(default)]
        name: Option<String>,
        /// Swift class name.
        #[serde(rename = "class")]
        class_name: String,
    },
}

/// Single resolved Expo module entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpoModuleEntry {
    /// npm package name (for example `expo-image`).
    pub package_name: String,
    /// Installed npm package version.
    pub package_version: String,
    /// CocoaPods specs belonging to this package.
    #[serde(default)]
    pub pods: Vec<ExpoPodEntry>,
    /// Swift module names exported by this package.
    #[serde(default)]
    pub swift_module_names: Vec<String>,
    /// True for debug-only modules such as `expo-dev-launcher` and `expo-dev-menu`.
    #[serde(default)]
    pub debug_only: bool,
    /// Discovered Swift module class references (SDK <= 57 strings or SDK 58+ objects).
    #[serde(default)]
    pub modules: Vec<ExpoModuleClassRef>,
    /// AppDelegate subscriber entries.
    #[serde(default)]
    pub app_delegate_subscribers: Vec<ExpoModuleClassRef>,
    /// `ReactDelegate` handler entries.
    #[serde(default)]
    pub react_delegate_handlers: Vec<ExpoModuleClassRef>,
}

/// Pod descriptor inside an [`ExpoModuleEntry`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpoPodEntry {
    /// CocoaPods pod name (for example `ExpoImage`).
    pub pod_name: String,
    /// Directory containing `<podName>.podspec`.
    pub podspec_dir: PathBuf,
}

/// Parsed output of `expo-modules-autolinking react-native-config --platform ios --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct RnAutolinkingManifest {
    /// Autolinked React Native packages keyed by npm package name.
    #[serde(default)]
    pub dependencies: BTreeMap<String, RnDependencyEntry>,
}

/// Single autolinked React Native dependency entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct RnDependencyEntry {
    /// Absolute path to the installed package root inside `node_modules/`.
    pub root: PathBuf,
    /// Display / package name.
    #[serde(default)]
    pub name: Option<String>,
    /// Platform-specific autolinking config.
    #[serde(default)]
    pub platforms: RnDependencyPlatforms,
}

/// Platform containers inside [`RnDependencyEntry`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct RnDependencyPlatforms {
    /// iOS autolinking metadata when the package supports iOS.
    #[serde(default)]
    pub ios: Option<RnIosPlatformConfig>,
}

/// iOS platform fields emitted by `react-native-config`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RnIosPlatformConfig {
    /// Path to the package's `.podspec` file.
    pub podspec_path: PathBuf,
    /// Optional pod version string.
    #[serde(default)]
    pub version: Option<String>,
}

/// Parses JSON bytes produced by `expo-modules-autolinking resolve --json`.
///
/// # Errors
///
/// Returns [`XdevError`] if the payload exceeds [`AUTOLINKING_JSON_BYTES_MAX`] or is invalid JSON.
pub fn parse_expo_autolinking(bytes: &[u8]) -> Result<ExpoAutolinkingManifest, XdevError> {
    if bytes.len() > AUTOLINKING_JSON_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("expo autolinking output exceeds {AUTOLINKING_JSON_BYTES_MAX} bytes"),
        ));
    }
    serde_json::from_slice(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid expo-modules-autolinking resolve JSON: {err}"),
        )
    })
}

/// Parses JSON bytes produced by `expo-modules-autolinking react-native-config --json`.
///
/// # Errors
///
/// Returns [`XdevError`] if the payload exceeds [`AUTOLINKING_JSON_BYTES_MAX`] or is invalid JSON.
pub fn parse_rn_autolinking(bytes: &[u8]) -> Result<RnAutolinkingManifest, XdevError> {
    if bytes.len() > AUTOLINKING_JSON_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("react-native autolinking output exceeds {AUTOLINKING_JSON_BYTES_MAX} bytes"),
        ));
    }
    serde_json::from_slice(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid react-native-config JSON: {err}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_expo_and_rn_autolinking_payloads() {
        let expo_json = br#"{
            "modules": [{
                "packageName": "expo-image",
                "packageVersion": "58.0.18",
                "pods": [{"podName": "ExpoImage", "podspecDir": "/app/node_modules/expo-image/ios"}],
                "swiftModuleNames": ["ExpoImage"],
                "debugOnly": false,
                "modules": [{"name": null, "class": "ImageModule"}, "LegacyModule"]
            }]
        }"#;
        let expo = parse_expo_autolinking(expo_json).unwrap();
        assert_eq!(expo.modules.len(), 1);
        assert_eq!(expo.modules[0].pods[0].pod_name, "ExpoImage");
        assert_eq!(expo.modules[0].modules.len(), 2);

        let rn_json = br#"{
            "dependencies": {
                "react-native-screens": {
                    "root": "/app/node_modules/react-native-screens",
                    "name": "react-native-screens",
                    "platforms": {
                        "ios": {
                            "podspecPath": "/app/node_modules/react-native-screens/RNScreens.podspec",
                            "version": "4.30.1"
                        }
                    }
                }
            }
        }"#;
        let rn = parse_rn_autolinking(rn_json).unwrap();
        let screens = rn.dependencies.get("react-native-screens").unwrap();
        assert!(screens.platforms.ios.is_some());
    }

    #[test]
    fn rejects_invalid_autolinking_json() {
        assert_eq!(
            parse_expo_autolinking(b"not-json").unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
        assert_eq!(
            parse_rn_autolinking(b"{").unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn provider_script_probes_module_scanner_before_loading() {
        assert!(EXPO_LINUX_PROVIDER_SCRIPT.contains("existsSync(scannerPath)"));
        assert!(EXPO_LINUX_PROVIDER_SCRIPT.contains("platforms/apple/moduleScanner.js"));
        assert!(EXPO_LINUX_PROVIDER_SCRIPT.contains("groupScannedPackageClasses"));
        assert!(EXPO_LINUX_PROVIDER_SCRIPT.contains("groupScannedModules"));
    }

    #[test]
    fn keeps_a_react_native_pod_shipped_next_to_an_expo_module() {
        let expo = parse_expo_autolinking(
            br#"{"modules":[
              {"packageName":"both","packageVersion":"1.0.0","pods":[{"podName":"ExpoAdapter","podspecDir":"/both/expo/ios"}]},
              {"packageName":"one","packageVersion":"1.0.0","pods":[{"podName":"One","podspecDir":"/one/ios"}]}
            ]}"#,
        )
        .unwrap();
        let rn = parse_rn_autolinking(
            br#"{"dependencies":{
              "both":{"root":"/both","platforms":{"ios":{"podspecPath":"/both/RNBoth.podspec"}}},
              "one":{"root":"/one","platforms":{"ios":{"podspecPath":"/one/ios/One.podspec"}}}
            }}"#,
        )
        .unwrap();
        assert_eq!(
            expo.packages_covering_rn(&rn),
            BTreeSet::from(["one".to_owned()])
        );
    }
}
