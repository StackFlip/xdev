//! Wait for Local Network access before the first live device React Native root.

use std::path::Path;

use xdev_core::autolinking::ExpoAutolinkingManifest;
use xdev_core::error::XdevError;
use xdev_core::fingerprint::METRO_STARTUP_SOURCE;
use xdev_core::overlay::SafeOutputRoot;

use crate::build_common::{LinuxBuildTarget, reset_generated};
use crate::expo_targets::GeneratedTargetSet;

const TARGET: &str = "XdevMetroStartup";
const SOURCE: &str = "Sources/XdevMetroStartup/Startup.m";

/// Both pipelines embed JS outside live Debug. Dev Launcher has its own startup flow.
pub(crate) fn stage(
    root: &SafeOutputRoot,
    targets: &mut GeneratedTargetSet,
    target: LinuxBuildTarget,
    embed_js: bool,
    port: u16,
    expo: Option<&ExpoAutolinkingManifest>,
) -> Result<(), XdevError> {
    let launcher = expo.is_some_and(|manifest| {
        manifest.modules.iter().any(|module| {
            matches!(
                module.package_name.as_str(),
                "expo-dev-launcher" | "expo-dev-client"
            )
        })
    });
    if target.is_simulator() || embed_js || launcher {
        return reset_generated(root, SOURCE);
    }
    let source = format!("#define XDEV_METRO_PORT \"{port}\"\n{METRO_STARTUP_SOURCE}");
    root.write_regenerable_if_changed(Path::new(SOURCE), source.as_bytes())?;
    targets.targets.push(format!(
        r#".target(name: "{TARGET}", sources: ["Startup.m"], publicHeadersPath: ".", cSettings: [.unsafeFlags(["-fobjc-arc"])], linkerSettings: [.linkedFramework("UIKit"), .linkedFramework("Network"), .unsafeFlags(["-Xlinker", "-ObjC"])])"#
    ));
    targets.app_dependencies.push(TARGET.to_owned());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn live_expo_and_bare_rn_stage_a_single_device_startup_target() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let expo = ExpoAutolinkingManifest::default();
        for manifest in [None, Some(&expo)] {
            let mut targets = GeneratedTargetSet::default();
            stage(
                &root,
                &mut targets,
                LinuxBuildTarget::DeviceArm64,
                false,
                8123,
                manifest,
            )
            .unwrap();
            assert_eq!(targets.app_dependencies, [TARGET]);
            assert_eq!(targets.targets.len(), 1);
            let source = fs::read_to_string(root.path().join(SOURCE)).unwrap();
            assert!(source.contains("#define XDEV_METRO_PORT \"8123\""));
            assert!(source.ends_with(METRO_STARTUP_SOURCE));
            assert!(!source.contains("RCTTriggerReload"));
        }
    }

    #[test]
    fn switching_away_from_live_device_builds_removes_the_helper() {
        use LinuxBuildTarget::{DeviceArm64, SimulatorArm64, SimulatorX86_64};
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let launcher: ExpoAutolinkingManifest = serde_json::from_str(
            r#"{"modules":[{"packageName":"expo-dev-launcher","packageVersion":"55"}]}"#,
        )
        .unwrap();
        for (target, embed_js, manifest) in [
            (SimulatorArm64, false, None),
            (SimulatorX86_64, false, None),
            (DeviceArm64, true, None),
            (DeviceArm64, false, Some(&launcher)),
        ] {
            let mut targets = GeneratedTargetSet::default();
            root.write_if_changed(Path::new(SOURCE), b"stale").unwrap();
            stage(&root, &mut targets, target, embed_js, 8081, manifest).unwrap();
            assert_eq!(targets.targets, Vec::<String>::new());
            assert_eq!(targets.app_dependencies, Vec::<String>::new());
            assert!(!root.path().join(SOURCE).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn never_writes_or_removes_through_an_escaping_sources_link() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("Sources")).unwrap();
        for embedded in [false, true] {
            let mut targets = GeneratedTargetSet::default();
            assert!(
                stage(
                    &root,
                    &mut targets,
                    LinuxBuildTarget::DeviceArm64,
                    embedded,
                    8081,
                    None
                )
                .is_err()
            );
        }
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
