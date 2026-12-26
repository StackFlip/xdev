//! Writes `Metadata.appintents` into a built app and its App Extensions.
//!
//! On a Mac an Xcode build phase does this. Swift Build on Linux compiles with the same
//! `-emit-const-values` output that phase reads, but does not run it, so xdev renders the metadata
//! from those files and the symbol tables of the linked executables.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use xdev_core::app_extension::app_extension_bundles;
use xdev_core::app_intents::{METADATA_DIRECTORY, render_app_intents_metadata};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::macho::{defined_swift_types, inspect_macho_file_for_cputype};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::swift_const_values::{SwiftConstType, parse_swift_const_values};

use crate::build_common::{LinuxBuildTarget, read_bounded_bytes};

/// Where Swift Build keeps compiler output, relative to the generated package.
const INTERMEDIATES_DIR: &str = ".build/out/Intermediates.noindex";

/// Largest `*-OutputFileMap.json` or `*.swiftconstvalues` file read.
const COMPILER_OUTPUT_BYTES_MAX: u64 = 64 * 1024 * 1024;

/// Most entries listed in one directory of compiler output.
const DIRECTORY_ENTRIES_MAX: usize = 100_000;

/// What [`stage_app_intents_metadata`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct AppIntentsReport {
    /// Bundles that got metadata, relative to the app bundle; the app itself is `.`.
    pub(crate) bundles: Vec<String>,
    /// What iOS will not know about, one sentence each, without repetition.
    pub(crate) warnings: BTreeSet<String>,
}

/// Compiler facts about every App Intents type in the current sources.
#[derive(Default)]
struct ConstValues {
    types: Vec<SwiftConstType>,
    files: usize,
    warnings: BTreeSet<String>,
}

/// Writes `Metadata.appintents` into `app_bundle_path` and each of its App Extensions that links
/// App Intents types. `platform_dir` is Swift Build's `<Configuration>-<platform>` directory name.
///
/// Must run before the bundles are signed. Constructs the metadata cannot describe do not fail the
/// build; the report lists them.
///
/// # Errors
///
/// Returns [`XdevError`] when compiler output or an executable cannot be read, or a bundle path
/// leads outside `app_root`.
pub(crate) fn stage_app_intents_metadata(
    app_root: &SafeOutputRoot,
    app_bundle_path: &Path,
    app_name: &str,
    platform_dir: &str,
    target: LinuxBuildTarget,
) -> Result<AppIntentsReport, XdevError> {
    let mut const_values = read_const_values(app_root.path(), platform_dir, target.arch())?;
    let bundle = app_root.open_subdir(app_bundle_path)?;
    let mut binaries = vec![(".".to_owned(), bundle.path().join(app_name))];
    for extension in app_extension_bundles(bundle.path())? {
        binaries.push((extension.label(), extension.executable_path()));
    }
    let mut report = AppIntentsReport {
        warnings: std::mem::take(&mut const_values.warnings),
        ..AppIntentsReport::default()
    };
    for (label, executable) in binaries {
        if !executable.is_file() {
            continue;
        }
        let linked = defined_swift_types(&executable, target.cputype())?;
        if lacks_compiler_facts(&const_values, &linked)
            && links_app_intents(&executable, target.cputype())?
        {
            report.warnings.insert(format!(
                "The App Intents of `{}` are not registered with iOS: the build left no record of them",
                executable.file_name().unwrap_or_default().to_string_lossy()
            ));
            continue;
        }
        let metadata = render_app_intents_metadata(&const_values.types, &linked);
        report.warnings.extend(metadata.notes);
        if metadata.files.is_empty() {
            continue;
        }
        let directory = bundle.open_subdir(&Path::new(&label).join(METADATA_DIRECTORY))?;
        for (name, contents) in &metadata.files {
            directory.write_if_changed(Path::new(name), contents)?;
        }
        report.bundles.push(label);
    }
    Ok(report)
}

/// Returns whether intents could exist without this module being able to see them: either the build
/// recorded no compiler facts at all, or it did and the executable has no Swift symbols to match.
fn lacks_compiler_facts(const_values: &ConstValues, linked: &BTreeSet<String>) -> bool {
    let declares_intents = || {
        const_values
            .types
            .iter()
            .any(|ty| ty.conforms_to("AppIntent"))
    };
    const_values.files == 0 || (linked.is_empty() && declares_intents())
}

fn links_app_intents(executable: &Path, cputype: u32) -> Result<bool, XdevError> {
    let inspection = inspect_macho_file_for_cputype(executable, Some(cputype), false)?;
    let mut dylibs = inspection
        .required_dylibs
        .iter()
        .chain(&inspection.weak_dylibs);
    Ok(dylibs.any(|dylib| dylib.ends_with("/AppIntents.framework/AppIntents")))
}

/// Reads the facts the compiler recorded for every Swift target of the package and its
/// dependencies, in a stable order.
fn read_const_values(
    app_root: &Path,
    platform_dir: &str,
    arch: &str,
) -> Result<ConstValues, XdevError> {
    let mut found = ConstValues::default();
    for package in list_dir(&app_root.join(INTERMEDIATES_DIR))? {
        for target in list_dir(&package.join(platform_dir))? {
            let objects = target.join("Objects-normal").join(arch);
            for file in list_dir(&objects)? {
                let is_map = file
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with("-OutputFileMap.json"));
                if is_map {
                    read_target_const_values(&objects, &file, &mut found)?;
                }
            }
        }
    }
    Ok(found)
}

/// Reads the files one target's output file map names. The directory may also hold output of
/// sources that no longer exist, which the map leaves out.
fn read_target_const_values(
    objects: &Path,
    map_path: &Path,
    found: &mut ConstValues,
) -> Result<(), XdevError> {
    #[derive(Deserialize)]
    struct Outputs {
        #[serde(rename = "const-values")]
        const_values: Option<PathBuf>,
    }
    let map = read_compiler_output(map_path)?.unwrap_or_default();
    let map: BTreeMap<String, Outputs> = serde_json::from_slice(&map).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid output file map {}: {err}", map_path.display()),
        )
    })?;
    for outputs in map.into_values() {
        let Some(path) = outputs.const_values else {
            continue;
        };
        let Some(name) = path.file_name() else {
            continue;
        };
        let Some(bytes) = read_compiler_output(&objects.join(name))? else {
            continue;
        };
        found.files += 1;
        match parse_swift_const_values(&bytes) {
            Ok(types) => found.types.extend(types),
            Err(err) => {
                found.warnings.insert(format!(
                    "The App Intents in `{}` are not registered with iOS: {err}",
                    name.to_string_lossy()
                ));
            }
        }
    }
    Ok(())
}

/// Reads one file the compiler wrote, or returns `None` when it does not exist.
fn read_compiler_output(path: &Path) -> Result<Option<Vec<u8>>, XdevError> {
    match read_bounded_bytes(path, COMPILER_OUTPUT_BYTES_MAX) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(XdevError::io(path, &err)),
    }
}

/// Lists a directory in name order. A missing directory, or a file in its place, has no entries.
fn list_dir(path: &Path) -> Result<Vec<PathBuf>, XdevError> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(err) => return Err(XdevError::io(path, &err)),
    };
    let mut paths = Vec::new();
    for entry in entries {
        if paths.len() >= DIRECTORY_ENTRIES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!(
                    "{} holds more than {DIRECTORY_ENTRIES_MAX} entries",
                    path.display()
                ),
            ));
        }
        paths.push(entry.map_err(|err| XdevError::io(path, &err))?.path());
    }
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;

    const APP_INTENTS_DYLIB: &str = "/System/Library/Frameworks/AppIntents.framework/AppIntents";
    const DEVICE: LinuxBuildTarget = LinuxBuildTarget::DeviceArm64;

    /// A generated package after `xtool dev build`, with an app and one widget extension.
    struct Fixture {
        dir: TempDir,
        app_root: SafeOutputRoot,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let app_root = SafeOutputRoot::open_or_create(&dir.path().join("app")).unwrap();
            let fixture = Self { dir, app_root };
            let widget = fixture.bundle().join("PlugIns/Widget.appex");
            fs::create_dir_all(&widget).unwrap();
            fs::write(
                widget.join("Info.plist"),
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
                 <key>CFBundleExecutable</key><string>Widget</string></dict></plist>",
            )
            .unwrap();
            fixture.link("Shop", &[]);
            fixture.link("PlugIns/Widget.appex/Widget", &[]);
            fixture
        }

        fn bundle(&self) -> PathBuf {
            self.app_root.path().join("xtool/Shop.app")
        }

        /// Links an executable that defines the given Swift types.
        fn link(&self, executable: &str, mangled_types: &[&str]) {
            let bytes = executable_bytes(mangled_types);
            fs::write(self.bundle().join(executable), bytes).unwrap();
        }

        fn objects(&self, target: &str, platform_dir: &str) -> PathBuf {
            self.app_root
                .path()
                .join(INTERMEDIATES_DIR)
                .join("Shop.build")
                .join(platform_dir)
                .join(format!("{target}-t.build/Objects-normal/arm64"))
        }

        /// Records compiler output for `target`: an output file map with one entry per source.
        fn compile(&self, target: &str, platform_dir: &str, sources: &[(&str, &str, String)]) {
            let objects = self.objects(target, platform_dir);
            fs::create_dir_all(&objects).unwrap();
            let mut map = serde_json::Map::new();
            for (source, output, contents) in sources {
                fs::write(objects.join(output), contents).unwrap();
                let output = objects.join(output);
                map.insert(
                    (*source).to_owned(),
                    json!({"const-values": output, "object": "a.o"}),
                );
            }
            map.insert("/src/Bridge.swift".to_owned(), json!({"object": "b.o"}));
            let path = objects.join(format!("{target}-OutputFileMap.json"));
            fs::write(path, Value::Object(map).to_string()).unwrap();
        }

        fn stage(&self, platform_dir: &str) -> Result<AppIntentsReport, XdevError> {
            stage_app_intents_metadata(&self.app_root, &self.bundle(), "Shop", platform_dir, DEVICE)
        }

        /// Returns the names of the intents registered in a bundle.
        fn registered(&self, bundle: &str) -> Vec<String> {
            let directory = self.bundle().join(bundle).join("Metadata.appintents");
            let version: Value =
                serde_json::from_slice(&fs::read(directory.join("version.json")).unwrap()).unwrap();
            assert_eq!(version["version"], "3.0");
            let data = fs::read(directory.join("extract.actionsdata")).unwrap();
            let data: Value = serde_json::from_slice(&data).unwrap();
            data["actions"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        }

        fn has_metadata(&self, bundle: &str) -> bool {
            self.bundle()
                .join(bundle)
                .join("Metadata.appintents")
                .exists()
        }
    }

    /// Builds an arm64 Mach-O file that loads `AppIntents` and has a local descriptor symbol for
    /// each type, as in a release build.
    fn executable_bytes(mangled_types: &[&str]) -> Vec<u8> {
        const LC_LOAD_DYLIB: u32 = 0xc;
        const LC_SYMTAB: u32 = 0x2;
        const N_SECT: u32 = 0x0e;
        let words = |values: &[u32]| -> Vec<u8> {
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        };
        let mut dylib_name = APP_INTENTS_DYLIB.as_bytes().to_vec();
        dylib_name.resize(dylib_name.len().next_multiple_of(8), 0);
        dylib_name.extend([0; 8]);
        let dylib_size = u32::try_from(24 + dylib_name.len()).unwrap();
        let mut dylib = words(&[LC_LOAD_DYLIB, dylib_size, 24, 0, 0, 0]);
        dylib.extend(dylib_name);

        let mut symbols = Vec::new();
        let mut strings = vec![0];
        for name in mangled_types {
            let offset = u32::try_from(strings.len()).unwrap();
            symbols.extend(words(&[offset, N_SECT, 0, 0]));
            strings.extend(format!("_$s{name}Mn\0").into_bytes());
        }
        let commands_size = dylib_size + 24;
        let symbols_start = 32 + commands_size;
        let strings_start = symbols_start + u32::try_from(symbols.len()).unwrap();
        let mut out = words(&[0xfeed_facf, 0x0100_000c, 0, 2, 2, commands_size, 0, 0]);
        out.extend(dylib);
        out.extend(words(&[
            LC_SYMTAB,
            24,
            symbols_start,
            u32::try_from(mangled_types.len()).unwrap(),
            strings_start,
            u32::try_from(strings.len()).unwrap(),
        ]));
        out.extend(symbols);
        out.extend(strings);
        out
    }

    fn intent(module: &str, name: &str) -> String {
        json!([{
            "typeName": format!("{module}.{name}"),
            "mangledTypeName": mangled(module, name),
            "conformances": ["AppIntents.AppIntent"],
            "properties": [{
                "label": "title", "type": "Foundation.LocalizedStringResource",
                "isStatic": "true", "valueKind": "RawLiteral", "value": name,
            }],
        }])
        .to_string()
    }

    fn mangled(module: &str, name: &str) -> String {
        format!("{}{module}{}{name}V", module.len(), name.len())
    }

    #[test]
    fn registers_each_bundles_own_intents() {
        let fixture = Fixture::new();
        fixture.compile(
            "Widget",
            "Debug-iphoneos",
            &[
                (
                    "/src/Pick.swift",
                    "Pick.swiftconstvalues",
                    intent("Widget", "Pick"),
                ),
                ("/src/View.swift", "View.swiftconstvalues", "[]".to_owned()),
            ],
        );
        fixture.compile(
            "Shared",
            "Debug-iphoneos",
            &[(
                "/src/Reload.swift",
                "Reload.swiftconstvalues",
                intent("Shared", "Reload"),
            )],
        );
        let (pick, reload) = (mangled("Widget", "Pick"), mangled("Shared", "Reload"));
        fixture.link("PlugIns/Widget.appex/Widget", &[&pick, &reload]);
        fixture.link("Shop", &[&reload]);

        let report = fixture.stage("Debug-iphoneos").unwrap();
        assert_eq!(report.bundles, [".", "PlugIns/Widget.appex"]);
        assert_eq!(report.warnings, BTreeSet::new());
        assert_eq!(
            fixture.registered("PlugIns/Widget.appex"),
            ["Pick", "Reload"]
        );
        assert_eq!(fixture.registered("."), ["Reload"]);

        // The app gets nothing when only the extension has intents.
        let fixture = Fixture::new();
        fixture.compile(
            "Widget",
            "Debug-iphoneos",
            &[(
                "/src/Pick.swift",
                "Pick.swiftconstvalues",
                intent("Widget", "Pick"),
            )],
        );
        fixture.link("PlugIns/Widget.appex/Widget", &[&pick]);
        fixture.link("Shop", &["4Shop4ViewV"]);
        let report = fixture.stage("Debug-iphoneos").unwrap();
        assert_eq!(report.bundles, ["PlugIns/Widget.appex"]);
        assert_eq!(report.warnings, BTreeSet::new());
        assert!(!fixture.has_metadata("."));
    }

    #[test]
    fn reads_only_current_output_of_the_built_configuration() {
        let fixture = Fixture::new();
        // A whole-module build has one output for the target, under an empty source name.
        fixture.compile(
            "Widget",
            "Release-iphoneos",
            &[(
                "",
                "Widget-primary.swiftconstvalues",
                intent("Widget", "Pick"),
            )],
        );
        fixture.compile(
            "Widget",
            "Debug-iphoneos",
            &[(
                "/src/Old.swift",
                "Old.swiftconstvalues",
                intent("Widget", "Old"),
            )],
        );
        // Left over from a source that was since deleted.
        let stale = fixture.objects("Widget", "Release-iphoneos");
        fs::write(
            stale.join("Gone.swiftconstvalues"),
            intent("Widget", "Gone"),
        )
        .unwrap();
        let types = ["Pick", "Old", "Gone"].map(|name| mangled("Widget", name));
        fixture.link(
            "PlugIns/Widget.appex/Widget",
            &types.each_ref().map(String::as_str),
        );

        let report = fixture.stage("Release-iphoneos").unwrap();
        assert_eq!(report.bundles, ["PlugIns/Widget.appex"]);
        assert_eq!(fixture.registered("PlugIns/Widget.appex"), ["Pick"]);
    }

    #[test]
    fn warns_when_intents_cannot_be_matched_to_the_executable() {
        // No compiler output at all.
        let fixture = Fixture::new();
        let report = fixture.stage("Debug-iphoneos").unwrap();
        assert_eq!(report.bundles, Vec::<String>::new());
        assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
        assert!(report.warnings.iter().any(|text| text.contains("`Widget`")));

        // Intents were compiled, but the executable was stripped.
        fixture.compile(
            "Widget",
            "Debug-iphoneos",
            &[(
                "/src/Pick.swift",
                "Pick.swiftconstvalues",
                intent("Widget", "Pick"),
            )],
        );
        fixture.link("Shop", &["4Shop4ViewV"]);
        let report = fixture.stage("Debug-iphoneos").unwrap();
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(!fixture.has_metadata("PlugIns/Widget.appex"));

        // An app without intents gives no reason to warn.
        fixture.compile(
            "Widget",
            "Debug-iphoneos",
            &[("/src/View.swift", "View.swiftconstvalues", "[]".to_owned())],
        );
        assert_eq!(
            fixture.stage("Debug-iphoneos").unwrap(),
            AppIntentsReport::default()
        );
    }

    #[test]
    fn keeps_other_intents_when_one_output_is_unreadable() {
        let fixture = Fixture::new();
        fixture.compile(
            "Widget",
            "Debug-iphoneos",
            &[
                ("/src/Bad.swift", "Bad.swiftconstvalues", "{".to_owned()),
                (
                    "/src/Pick.swift",
                    "Pick.swiftconstvalues",
                    intent("Widget", "Pick"),
                ),
            ],
        );
        fixture.link("PlugIns/Widget.appex/Widget", &[&mangled("Widget", "Pick")]);
        fixture.link("Shop", &["4Shop4ViewV"]);

        let report = fixture.stage("Debug-iphoneos").unwrap();
        assert_eq!(fixture.registered("PlugIns/Widget.appex"), ["Pick"]);
        let [warning] = report.warnings.iter().collect::<Vec<_>>()[..] else {
            panic!("expected one warning: {:?}", report.warnings);
        };
        assert!(warning.contains("Bad.swiftconstvalues"), "{warning}");

        let objects = fixture.objects("Widget", "Debug-iphoneos");
        let oversized = fs::File::create(objects.join("Bad.swiftconstvalues")).unwrap();
        oversized.set_len(COMPILER_OUTPUT_BYTES_MAX + 1).unwrap();
        assert!(fixture.stage("Debug-iphoneos").is_err());

        fs::write(objects.join("Widget-OutputFileMap.json"), "[]").unwrap();
        assert!(fixture.stage("Debug-iphoneos").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_write_outside_the_bundle() {
        let fixture = Fixture::new();
        fixture.compile(
            "Widget",
            "Debug-iphoneos",
            &[(
                "/src/Pick.swift",
                "Pick.swiftconstvalues",
                intent("Widget", "Pick"),
            )],
        );
        fixture.link("PlugIns/Widget.appex/Widget", &[&mangled("Widget", "Pick")]);
        let outside = fixture.dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let link = fixture
            .bundle()
            .join("PlugIns/Widget.appex/Metadata.appintents");
        std::os::unix::fs::symlink(&outside, link).unwrap();

        assert!(fixture.stage("Debug-iphoneos").is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }
}
