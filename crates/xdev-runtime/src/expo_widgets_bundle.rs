//! Stages `ExpoWidgets.bundle`, the JavaScript runtime that `expo-widgets` loads in an extension.
//!
//! In an Xcode build a script phase of the `ExpoWidgets` pod creates it. Everything is written
//! below the app package here, never to `node_modules/expo-widgets/bundle/build` (ADR-002).

use std::fs;
use std::path::{Path, PathBuf};

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::plist_util::build_bundle_info_plist;

use crate::build_common::{
    read_bounded_bytes, require_bundle, reset_generated, resolve_node_package_root, run_checked_cmd,
};

/// Swift module of the `expo-widgets` package.
pub(crate) const EXPO_WIDGETS_MODULE: &str = "ExpoWidgets";
/// Path of the staged bundle relative to the app package.
pub(crate) const EXPO_WIDGETS_BUNDLE: &str = "Resources/ExpoWidgets.bundle";
/// File next to a widget target's sources that lists its widgets and their initial layouts.
pub(crate) const LAYOUT_CONFIG_FILE: &str = "ExpoWidgetsLayoutRegistry.config.json";

const LAYOUT_REGISTRY_FILE: &str = "ExpoWidgetsLayoutRegistry.json";
const EMPTY_LAYOUT_REGISTRY: &[u8] = b"{\"widgets\":{}}\n";
const EXPORT_SCRIPT: &str = include_str!("expo_widgets_export.mjs");
const EXPORT_STAGE_DIR: &str = ".expo-widgets-stage";
const UPSTREAM_SCRIPT: &str = "scripts/build-bundle.mjs";
const SCRIPT_BYTES_MAX: u64 = 1024 * 1024;
const LAYOUT_CONFIG_BYTES_MAX: u64 = 1024 * 1024;

/// Inputs for [`stage_expo_widgets_bundle`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExpoWidgetsRequest<'a> {
    pub node_bin: &'a Path,
    pub project_dir: &'a Path,
    /// Existing [`LAYOUT_CONFIG_FILE`]s of the project's widget targets.
    pub layout_configs: &'a [PathBuf],
    pub deployment_target: &'a str,
}

/// Builds [`EXPO_WIDGETS_BUNDLE`] in the app package.
///
/// # Errors
///
/// Returns [`XdevError`] when `expo-widgets` is not installed, its JavaScript cannot be bundled, or
/// a widget's initial layout does not register itself.
pub(crate) fn stage_expo_widgets_bundle(
    app_root: &SafeOutputRoot,
    request: ExpoWidgetsRequest<'_>,
) -> Result<(), XdevError> {
    // Metro knows files only by their real paths.
    let project = fs::canonicalize(request.project_dir)
        .map_err(|err| XdevError::io(request.project_dir, &err))?;
    let package =
        resolve_node_package_root(request.node_bin, &project, "expo-widgets/package.json")
            .map_err(|err| {
                XdevError::new(
                    ErrorCode::ProjectNotFound,
                    format!(
                        "an App Extension imports ExpoWidgets, but the expo-widgets package was not found: {}",
                        err.message()
                    ),
                )
                .with_hint("install it with `npx expo install expo-widgets`")
            })?;
    reset_generated(app_root, EXPO_WIDGETS_BUNDLE)?;
    reset_generated(app_root, EXPORT_STAGE_DIR)?;
    let bundle = app_root.open_subdir(Path::new(EXPO_WIDGETS_BUNDLE))?;
    let stage = app_root.open_subdir(Path::new(EXPORT_STAGE_DIR))?;
    let export = WidgetsExport {
        node_bin: request.node_bin,
        project: &project,
        package: &package,
        script: stage
            .write_if_changed(&stage.path().join("export.mjs"), EXPORT_SCRIPT.as_bytes())?,
    };

    export.runtime(&bundle.path().join("ExpoWidgets.bundle"))?;
    let registry = bundle.path().join(LAYOUT_REGISTRY_FILE);
    let configs = configs_with_initial_layouts(request.layout_configs)?;
    if configs.is_empty() {
        bundle.write_if_changed(&registry, EMPTY_LAYOUT_REGISTRY)?;
    } else {
        export.layout_registry(&registry, &configs)?;
    }
    let plist = build_bundle_info_plist(
        "org.cocoapods.ExpoWidgets",
        EXPO_WIDGETS_MODULE,
        "BNDL",
        None,
        Some(request.deployment_target),
    )?;
    bundle.write_if_changed(&bundle.path().join("Info.plist"), &plist)?;
    reset_generated(app_root, EXPORT_STAGE_DIR)
}

struct WidgetsExport<'a> {
    node_bin: &'a Path,
    project: &'a Path,
    package: &'a Path,
    script: PathBuf,
}

impl WidgetsExport<'_> {
    fn runtime(&self, output: &Path) -> Result<(), XdevError> {
        let upstream = self.package.join(UPSTREAM_SCRIPT);
        if honors_output_argument(&upstream) {
            self.run(&[&upstream, self.project, Path::new("ios"), output])?;
        } else {
            self.run(&[
                &self.script,
                Path::new("bundle"),
                self.package,
                self.project,
                output,
            ])?;
        }
        require_bundle(output)
    }

    fn layout_registry(&self, output: &Path, configs: &[&Path]) -> Result<(), XdevError> {
        let mut args = vec![
            self.script.as_path(),
            Path::new("layout-registry"),
            self.package,
            self.project,
            output,
        ];
        args.extend(configs);
        self.run(&args)?;
        require_bundle(output)
    }

    fn run(&self, args: &[&Path]) -> Result<(), XdevError> {
        let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let node = self.node_bin.to_string_lossy();
        run_checked_cmd(
            self.node_bin,
            &args,
            self.project,
            &[("NODE_BINARY", &node)],
        )
    }
}

/// Reports whether the package's script writes to the output path it is given. Earlier versions
/// ignore it and write into the package itself.
fn honors_output_argument(script: &Path) -> bool {
    read_bounded_bytes(script, SCRIPT_BYTES_MAX).is_ok_and(|bytes| {
        String::from_utf8_lossy(&bytes).contains("bundleOutput ?? defaultBundleOutput")
    })
}

/// Selects the configs in which at least one widget has an initial layout to extract.
fn configs_with_initial_layouts(configs: &[PathBuf]) -> Result<Vec<&Path>, XdevError> {
    let mut selected = Vec::new();
    for path in configs {
        let bytes = read_bounded_bytes(path, LAYOUT_CONFIG_BYTES_MAX)
            .map_err(|err| XdevError::io(path, &err))?;
        let config: serde_json::Value = serde_json::from_slice(&bytes).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed parsing {}: {err}", path.display()),
            )
        })?;
        let has_layout = config
            .get("widgets")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|widgets| {
                widgets
                    .iter()
                    .filter_map(|widget| widget.get("initialLayout"))
                    .any(|layout| !layout.is_null())
            });
        if has_layout {
            selected.push(path.as_path());
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::test_support::make_executable;

    struct Fixture {
        dir: TempDir,
        app_root: SafeOutputRoot,
        node: PathBuf,
    }

    impl Fixture {
        /// A project with `expo-widgets` and a `node` that logs its arguments and writes its fifth
        /// (upstream script: fourth) argument.
        fn new(upstream_script: &str) -> Self {
            let dir = TempDir::new().unwrap();
            let package = dir.path().join("app/node_modules/expo-widgets");
            fs::create_dir_all(package.join("scripts")).unwrap();
            fs::write(package.join("package.json"), "{}").unwrap();
            fs::write(package.join(UPSTREAM_SCRIPT), upstream_script).unwrap();
            let node = dir.path().join("node");
            fs::write(
                &node,
                format!(
                    "#!/bin/sh\necho \"$*\" >> '{}'\n\
                     case \"$1\" in *build-bundle.mjs) out=$4;; *) out=$5;; esac\n\
                     printf 'made by %s' \"$2\" > \"$out\"\n",
                    dir.path().join("node.log").display()
                ),
            )
            .unwrap();
            make_executable(&node).unwrap();
            let app_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
            Self {
                dir,
                app_root,
                node,
            }
        }

        fn config(&self, body: &str) -> PathBuf {
            let path = self.dir.path().join("app").join(LAYOUT_CONFIG_FILE);
            fs::write(&path, body).unwrap();
            path
        }

        fn stage(&self, layout_configs: &[PathBuf]) -> Result<(), XdevError> {
            stage_expo_widgets_bundle(
                &self.app_root,
                ExpoWidgetsRequest {
                    node_bin: &self.node,
                    project_dir: &self.dir.path().join("app"),
                    layout_configs,
                    deployment_target: "16.4",
                },
            )
        }

        fn staged(&self, name: &str) -> String {
            fs::read_to_string(self.app_root.path().join(EXPO_WIDGETS_BUNDLE).join(name)).unwrap()
        }

        fn log(&self) -> String {
            fs::read_to_string(self.dir.path().join("node.log")).unwrap()
        }

        fn package_files(&self) -> usize {
            let package = self.dir.path().join("app/node_modules/expo-widgets");
            fs::read_dir(&package).unwrap().count()
                + fs::read_dir(package.join("scripts")).unwrap().count()
        }
    }

    const CURRENT_SCRIPT: &str = "path.resolve(projectRoot, bundleOutput ?? defaultBundleOutput);";

    #[test]
    fn stages_the_runtime_and_an_empty_registry_outside_node_modules() {
        let fixture = Fixture::new(CURRENT_SCRIPT);
        let config = fixture.config(r#"{"widgets": [{"name": "Plain", "initialLayout": null}]}"#);
        fixture.stage(&[config]).unwrap();

        assert!(fixture.staged("ExpoWidgets.bundle").starts_with("made by"));
        assert_eq!(
            fixture.staged("ExpoWidgetsLayoutRegistry.json"),
            "{\"widgets\":{}}\n"
        );
        assert!(fixture.staged("Info.plist").contains("BNDL"));
        let log = fixture.log();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("expo-widgets/scripts/build-bundle.mjs"));
        assert!(log.contains(" ios "));
        assert_eq!(fixture.package_files(), 3);
        assert!(!fixture.app_root.path().join(EXPORT_STAGE_DIR).exists());
    }

    #[test]
    fn extracts_initial_layouts_with_its_own_script() {
        let fixture = Fixture::new(CURRENT_SCRIPT);
        let config =
            fixture.config(r#"{"widgets": [{"name": "Trends", "initialLayout": "a.tsx"}]}"#);
        fixture.stage(std::slice::from_ref(&config)).unwrap();
        assert_eq!(
            fixture.staged("ExpoWidgetsLayoutRegistry.json"),
            "made by layout-registry"
        );
        let log = fixture.log();
        let last = log.lines().last().unwrap();
        assert!(last.contains(EXPORT_STAGE_DIR));
        assert!(last.ends_with(&*config.to_string_lossy()));
        assert_eq!(fixture.package_files(), 3);
    }

    #[test]
    fn never_runs_a_package_script_that_ignores_the_output_path() {
        let fixture = Fixture::new("write(path.join(__dirname, '../bundle/build'));");
        fixture.stage(&[]).unwrap();
        assert_eq!(fixture.staged("ExpoWidgets.bundle"), "made by bundle");
        assert!(!fixture.log().contains("build-bundle.mjs"));
    }

    #[test]
    fn explains_a_missing_package_and_a_malformed_config() {
        let fixture = Fixture::new(CURRENT_SCRIPT);
        let config = fixture.config("{");
        let err = fixture.stage(&[config]).unwrap_err();
        assert!(err.message().contains(LAYOUT_CONFIG_FILE));

        fs::remove_dir_all(fixture.dir.path().join("app/node_modules/expo-widgets")).unwrap();
        let err = fixture.stage(&[]).unwrap_err();
        assert!(err.message().contains("imports ExpoWidgets"), "{err}");
    }
}
