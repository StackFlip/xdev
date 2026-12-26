//! Compiles the JavaScript of a release app to Hermes bytecode ahead of time.
//!
//! Hermes otherwise parses the whole bundle at every launch. A bytecode file only loads in the VM
//! it was compiled for, and any other VM stops the app at launch with "Wrong bytecode version", so
//! a compiler is used only when its version is known to equal that of the embedded VM.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::error::XdevError;
use xdev_core::model::{BuildConfiguration, RunIosOptions};
use xdev_core::release::sha256_file_streaming;

use crate::artifacts::resolve_hermes_version;
use crate::build_common::{emit_build_phase, require_bundle, resolve_node_package_root};

/// First bytes of every Hermes bytecode file.
const BYTECODE_MAGIC: [u8; 8] = 0x1F19_03C1_03BC_1FC6_u64.to_le_bytes();

/// Folder of the compiler that npm packages ship for this host.
const HOST_COMPILER: &str = if cfg!(target_os = "macos") {
    "hermesc/osx-bin/hermesc"
} else {
    "hermesc/linux64-bin/hermesc"
};

/// Longest part of the compiler's own message repeated to the user.
const COMPILER_MESSAGE_CHARS_MAX: usize = 300;

/// Name of the bundle in the build folder and in the app.
const BUNDLE_NAME: &str = "main.jsbundle";

/// Name of the source map that belongs to [`BUNDLE_NAME`].
const SOURCE_MAP_NAME: &str = "main.jsbundle.map";

/// A `hermesc` that matches the VM embedded in the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HermesCompiler {
    path: PathBuf,
    node_bin: PathBuf,
    /// React Native's script that joins Metro's source map with the compiler's.
    compose_script: PathBuf,
}

impl HermesCompiler {
    /// Finds the compiler installed with `react-native`.
    ///
    /// Since 0.83 it is the npm package `hermes-compiler`, whose version is the VM's. Before that
    /// `react-native` contains it, but only for the older of the two engines it can select.
    /// Only `Release` builds are compiled, so any other `configuration` finds none.
    #[must_use]
    pub fn find(
        configuration: BuildConfiguration,
        node_bin: &Path,
        rn_root: &Path,
    ) -> Option<Self> {
        if configuration != BuildConfiguration::Release {
            return None;
        }
        let vm_version = resolve_hermes_version(rn_root).ok()?;
        let package = resolve_node_package_root(node_bin, rn_root, "hermes-compiler/package.json")
            .ok()
            .filter(|root| package_version(root).as_deref() == Some(vm_version.as_str()))
            .map(|root| root.join(HOST_COMPILER));
        let bundled = || {
            let sdks = rn_root.join("sdks");
            (!sdks.join(".hermesv1version").exists()).then(|| sdks.join(HOST_COMPILER))
        };
        package
            .or_else(bundled)
            .filter(|path| path.is_file())
            .map(|path| Self {
                path,
                node_bin: node_bin.to_path_buf(),
                compose_script: rn_root.join("scripts/compose-source-maps.js"),
            })
    }

    /// Replaces the JavaScript in `bundle` with optimized bytecode, and Metro's source map in
    /// `source_map` with one that leads from the bytecode to the original files.
    ///
    /// # Errors
    ///
    /// Returns the reason when the bundle still holds the JavaScript, or when it was compiled but
    /// has no source map.
    pub fn compile_in_place(&self, bundle: &Path, source_map: &Path) -> Result<(), String> {
        let compiled = bundle.with_extension("hbc-partial");
        let compiled_map = bundle.with_extension("hbc-partial.map");
        let result = self
            .compile(bundle, &compiled)
            .and_then(|()| self.compose(&compiled_map, source_map));
        for leftover in [&compiled, &compiled_map] {
            drop(fs::remove_file(leftover));
        }
        if result.is_err() {
            // Metro's map alone does not fit the bytecode.
            drop(fs::remove_file(source_map));
        }
        result
    }

    fn compile(&self, bundle: &Path, output: &Path) -> Result<(), String> {
        let mut command = Command::new(&self.path);
        command
            .args(["-emit-binary", "-O", "-w", "-max-diagnostic-width=80"])
            .args(["-output-source-map", "-out"])
            .args([output, bundle]);
        run_quietly(&mut command, "hermesc")?;
        if !is_bytecode(output) {
            return Err("hermesc wrote no bytecode".to_owned());
        }
        fs::rename(output, bundle).map_err(|err| err.to_string())
    }

    fn compose(&self, compiled_map: &Path, source_map: &Path) -> Result<(), String> {
        let composed = compiled_map.with_extension("map-partial");
        let mut command = Command::new(&self.node_bin);
        command
            .args([self.compose_script.as_path(), source_map, compiled_map])
            .arg("-o")
            .arg(&composed);
        let result = run_quietly(&mut command, "compose-source-maps")
            .and_then(|()| fs::rename(&composed, source_map).map_err(|err| err.to_string()));
        drop(fs::remove_file(&composed));
        result.map_err(|reason| format!("JavaScript errors cannot be read back: {reason}"))
    }
}

/// Runs a tool and repeats only its first message, when it fails.
fn run_quietly(command: &mut Command, name: &str) -> Result<(), String> {
    let output = command
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("{name} did not start: {err}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail: String = stderr
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .chars()
        .take(COMPILER_MESSAGE_CHARS_MAX)
        .collect();
    Err(format!("{name} failed ({}): {detail}", output.status))
}

/// Finds the source map of the bundle in `app`, if the build folder still has it.
///
/// An app from the build cache can be older than the files in the build folder, so the map only
/// counts when the bundle beside it is the packaged one.
#[must_use]
pub fn matching_source_map(build_root: &Path, app: &Path) -> Option<PathBuf> {
    let map = build_root.join(SOURCE_MAP_NAME);
    if !map.is_file() {
        return None;
    }
    let digest = |dir: &Path| sha256_file_streaming(&dir.join(BUNDLE_NAME)).ok();
    let packaged = digest(app)?;
    (digest(build_root)? == packaged).then_some(map)
}

/// Where Metro writes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BundleOutput<'a> {
    /// The JavaScript file.
    pub(crate) bundle: &'a Path,
    /// Images and fonts the bundle refers to.
    pub(crate) assets_dir: &'a Path,
    /// The source map, when the bundle will be compiled to bytecode.
    pub(crate) source_map: Option<&'a Path>,
}

impl BundleOutput<'_> {
    /// Extra Metro arguments for a bundle that will be compiled. Bytecode holds no source text, so
    /// minifying would save nothing and only make the names in error reports unreadable.
    pub(crate) fn bytecode_args(&self) -> Vec<String> {
        self.source_map.map_or_else(Vec::new, |map| {
            let map = map.to_string_lossy().into_owned();
            ["--minify", "false", "--sourcemap-output"]
                .map(str::to_owned)
                .into_iter()
                .chain([map])
                .collect()
        })
    }
}

/// Lets `export` write the bundle, and compiles it for a release when a matching compiler exists.
///
/// A bundle that cannot be compiled stays JavaScript, which the app can run as well.
pub(crate) fn export_and_compile(
    options: &RunIosOptions,
    node_bin: &Path,
    rn_root: &Path,
    bundle: &Path,
    assets_dir: &Path,
    export: impl FnOnce(BundleOutput<'_>) -> Result<(), XdevError>,
) -> Result<(), XdevError> {
    let compiler = HermesCompiler::find(options.configuration, node_bin, rn_root);
    let source_map = bundle.with_file_name(SOURCE_MAP_NAME);
    export(BundleOutput {
        bundle,
        assets_dir,
        source_map: compiler.as_ref().map(|_| source_map.as_path()),
    })?;
    require_bundle(bundle)?;
    let Some(compiler) = compiler else {
        return Ok(());
    };
    emit_build_phase(
        options.output_format,
        "Compiling JavaScript to Hermes bytecode...",
    );
    if let Err(reason) = compiler.compile_in_place(bundle, &source_map) {
        let note = if is_bytecode(bundle) {
            format!("Compiled without a source map. {reason}")
        } else {
            format!("The app keeps its JavaScript as source: {reason}")
        };
        emit_build_phase(options.output_format, &note);
    }
    Ok(())
}

/// Reports whether `path` is a Hermes bytecode file.
#[must_use]
pub fn is_bytecode(path: &Path) -> bool {
    let mut magic = [0u8; BYTECODE_MAGIC.len()];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok_and(|()| magic == BYTECODE_MAGIC)
}

fn package_version(root: &Path) -> Option<String> {
    let bytes = fs::read(root.join("package.json")).ok()?;
    let doc: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("version")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::*;

    const VM: &str = "250829098.0.16";

    fn write_compiler(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `react-native` using the V1 engine at version [`VM`], with both kinds of compiler installed.
    fn react_native(dir: &TempDir, compiler_version: &str) -> (PathBuf, PathBuf) {
        let modules = dir.path().join("node_modules");
        let rn_root = modules.join("react-native");
        let package = modules.join("hermes-compiler");
        fs::create_dir_all(rn_root.join("sdks")).unwrap();
        fs::write(
            rn_root.join("sdks/.hermesv1version"),
            format!("hermes-v{VM}"),
        )
        .unwrap();
        write_compiler(&rn_root.join("sdks").join(HOST_COMPILER), "exit 1");
        write_compiler(&package.join(HOST_COMPILER), "exit 1");
        fs::write(
            package.join("package.json"),
            format!("{{\"version\":\"{compiler_version}\"}}"),
        )
        .unwrap();
        (rn_root, package)
    }

    fn find(rn_root: &Path) -> Option<PathBuf> {
        let node = Path::new("/nonexistent/node");
        assert_eq!(
            HermesCompiler::find(BuildConfiguration::Debug, node, rn_root),
            None
        );
        HermesCompiler::find(BuildConfiguration::Release, node, rn_root).map(|found| found.path)
    }

    #[test]
    fn uses_a_compiler_only_when_it_matches_the_vm() {
        let dir = crate::test_support::canonical_tempdir().unwrap();
        let (rn_root, package) = react_native(&dir, VM);
        assert_eq!(find(&rn_root), Some(package.join(HOST_COMPILER)));

        // Another version would crash at launch, and the bundled one is for the older engine.
        let dir = crate::test_support::canonical_tempdir().unwrap();
        let (rn_root, _) = react_native(&dir, "250829098.0.17");
        assert_eq!(find(&rn_root), None);

        // Without the V1 engine, react-native's own compiler belongs to its VM.
        let sdks = rn_root.join("sdks");
        fs::remove_file(sdks.join(".hermesv1version")).unwrap();
        assert_eq!(find(&rn_root), None, "the VM version is unknown");
        fs::create_dir(sdks.join("hermes-engine")).unwrap();
        fs::write(
            sdks.join("hermes-engine/version.properties"),
            "HERMES_VERSION_NAME=0.14.0\n",
        )
        .unwrap();
        assert_eq!(find(&rn_root), Some(sdks.join(HOST_COMPILER)));
        fs::remove_file(sdks.join(HOST_COMPILER)).unwrap();
        assert_eq!(find(&rn_root), None);
    }

    /// Shell code that writes bytecode and its map to the path after `-out`.
    const COMPILES: &str = "while [ \"$1\" != -out ]; do shift; done\n\
        printf '\\306\\037\\274\\003\\301\\003\\031\\037rest' > \"$2\"; echo compiled > \"$2.map\"";

    /// Stand-in for `node compose-source-maps.js <metro map> <compiler map> -o <output>`.
    const COMPOSES: &str = "cat \"$2\" \"$3\" > \"$5\"";

    #[test]
    fn a_bundle_is_replaced_only_by_bytecode() {
        let dir = TempDir::new().unwrap();
        let bundle = dir.path().join(BUNDLE_NAME);
        let map = dir.path().join(SOURCE_MAP_NAME);
        let tools = TempDir::new().unwrap();
        let compiler = HermesCompiler {
            path: tools.path().join("hermesc"),
            node_bin: tools.path().join("node"),
            compose_script: tools.path().join("compose.js"),
        };
        let run = |compile: &str, compose: &str| {
            fs::write(&bundle, "let a = 1;").unwrap();
            fs::write(&map, "metro\n").unwrap();
            write_compiler(&compiler.path, compile);
            write_compiler(&compiler.node_bin, compose);
            let result = compiler.compile_in_place(&bundle, &map);
            // No partial files, and no map that does not fit the bundle.
            let files = fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(files, 1 + usize::from(result.is_ok()));
            assert_eq!(map.exists(), result.is_ok());
            result
        };
        for (body, expected) in [
            ("echo 'main.jsbundle:1:5: error: bad' >&2; exit 2", "1:5"),
            (
                "while [ \"$1\" != -out ]; do shift; done; echo text > \"$2\"",
                "no bytecode",
            ),
        ] {
            let reason = run(body, COMPOSES).unwrap_err();
            assert!(reason.contains(expected), "{reason}");
            assert_eq!(fs::read(&bundle).unwrap(), b"let a = 1;");
            assert!(!is_bytecode(&bundle));
        }

        let reason = run(COMPILES, "echo 'no such module' >&2; exit 1").unwrap_err();
        assert!(reason.contains("no such module"), "{reason}");
        assert!(is_bytecode(&bundle));

        run(COMPILES, COMPOSES).unwrap();
        assert!(is_bytecode(&bundle));
        assert_eq!(fs::read_to_string(&map).unwrap(), "metro\ncompiled\n");
    }

    #[test]
    fn a_source_map_must_belong_to_the_packaged_bundle() {
        let build = TempDir::new().unwrap();
        let app = TempDir::new().unwrap();
        for dir in [&build, &app] {
            fs::write(dir.path().join(BUNDLE_NAME), "one").unwrap();
        }
        assert_eq!(matching_source_map(build.path(), app.path()), None);
        let map = build.path().join(SOURCE_MAP_NAME);
        fs::write(&map, "{}").unwrap();
        assert_eq!(matching_source_map(build.path(), app.path()), Some(map));
        fs::write(app.path().join(BUNDLE_NAME), "two").unwrap();
        assert_eq!(matching_source_map(build.path(), app.path()), None);
    }

    #[test]
    fn metro_is_asked_for_a_map_only_for_bytecode() {
        let path = Path::new("/build/main.jsbundle");
        let mut output = BundleOutput {
            bundle: path,
            assets_dir: path,
            source_map: None,
        };
        assert_eq!(output.bytecode_args(), Vec::<String>::new());
        output.source_map = Some(Path::new("/build/main.jsbundle.map"));
        assert_eq!(
            output.bytecode_args().join(" "),
            "--minify false --sourcemap-output /build/main.jsbundle.map"
        );
    }
}
