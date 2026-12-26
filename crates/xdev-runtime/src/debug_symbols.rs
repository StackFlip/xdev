//! Moves the debug symbols of a release app into `.dSYM` bundles and strips them from the app.
//!
//! Works only on a staged copy of the app, and strips a binary only once its `.dSYM` is on disk
//! and carries the same `LC_UUID`, so a crash report stays readable after the build is gone.
//!
//! `dsymutil` is slow for an app executable, so each `.dSYM` with source lines records what it was
//! made from, and a later release of the same native code keeps it. The `LC_UUID` cannot decide
//! that: it stays the same when an edit only moves code to other lines.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::codesign::{has_restorable_adhoc_signature, restore_adhoc_signature};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::macho::{MachOInspection, app_binaries, debug_object_files, inspect_macho_file};
use xdev_core::overlay::StagingDir;
use xdev_core::release::sha256_file_streaming;

use crate::toolchain::{EnvSnapshot, ToolchainProbe};

/// Longest part of a failed tool's own message repeated to the user.
const TOOL_MESSAGE_CHARS_MAX: usize = 300;

/// Record inside a `.dSYM` of the inputs it was made from and of its own files.
const RECORD_FILE: &str = "Contents/Resources/xdev-inputs.txt";
/// First line of the record. Change it whenever the `dsymutil` arguments or the record change.
const RECORD_HEADER: &str = "xdev-dsym 1";
const RECORD_BYTES_MAX: u64 = 1024;

/// The two tools that separate debug symbols on Linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolTools {
    /// `dsymutil` from the Darwin SDK bundle or the Swift toolchain.
    pub dsymutil: PathBuf,
    /// `llvm-objcopy` from the Swift toolchain.
    pub objcopy: PathBuf,
}

/// One written `.dSYM` bundle.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugSymbolBundle {
    /// Binary the symbols belong to, relative to the app bundle.
    pub binary: String,
    /// Path of the `.dSYM` bundle.
    pub path: PathBuf,
    /// `LC_UUID` shared by the binary and its symbols.
    pub uuid: String,
    /// `true` when crash reports can show files and lines. Prebuilt frameworks come without their
    /// object files, so their symbols contain function names only.
    pub source_lines: bool,
}

/// A binary that stayed as it was built.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnstrippedBinary {
    /// Binary path relative to the app bundle.
    pub binary: String,
    /// Why its symbols were not separated.
    pub reason: String,
}

/// Result of [`separate_debug_symbols`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugSymbolsReport {
    /// Directory holding the `.dSYM` bundles.
    pub directory: PathBuf,
    /// Written bundles, the app executable first.
    pub bundles: Vec<DebugSymbolBundle>,
    /// Bytes the uncompressed app became smaller.
    pub bytes_removed: u64,
    /// Binaries that were left as they were.
    pub unstripped: Vec<UnstrippedBinary>,
}

impl SymbolTools {
    /// Finds both tools in the Darwin SDK bundle, next to `swift`, or on `PATH`.
    ///
    /// # Errors
    ///
    /// Returns the name of the first missing tool.
    pub fn find(probe: &ToolchainProbe, env: &EnvSnapshot) -> Result<Self, &'static str> {
        let sdk_tools = probe
            .darwin_sdk
            .as_ref()
            .and_then(|sdk| sdk.ld64_lld.parent());
        let swift_tools = probe.swift_bin.as_deref().and_then(Path::parent);
        let dirs: Vec<PathBuf> = sdk_tools
            .into_iter()
            .chain(swift_tools)
            .map(Path::to_path_buf)
            .chain(std::env::split_paths(&env.path))
            .filter(|dir| dir.is_absolute())
            .collect();
        let find = |name: &'static str| {
            dirs.iter()
                .map(|dir| dir.join(name))
                .find(|candidate| is_executable(candidate))
                .ok_or(name)
        };
        Ok(Self {
            dsymutil: find("dsymutil")?,
            objcopy: find("llvm-objcopy")?,
        })
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Writes a `.dSYM` for every binary in `app` to `directory` and strips those binaries.
///
/// `app` must be a private copy, because its binaries are replaced. A binary that was signed ad hoc
/// (as xdev does for apps with entitlements) keeps its identifier and entitlements. A binary
/// signed with a certificate, or whose tools fail, keeps its symbols and is listed in
/// [`DebugSymbolsReport::unstripped`].
///
/// # Errors
///
/// Returns [`XdevError`] when the app's binaries cannot be listed or `directory` cannot be used.
pub fn separate_debug_symbols(
    app: &Path,
    executable_name: &str,
    directory: &Path,
    tools: &SymbolTools,
) -> Result<DebugSymbolsReport, XdevError> {
    let binaries = app_binaries(app, executable_name)?;
    if directory.is_symlink() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unsafe debug symbols path: {}", directory.display()),
        ));
    }
    fs::create_dir_all(directory).map_err(|err| XdevError::io(directory, &err))?;
    let app_root = fs::canonicalize(app).map_err(|err| XdevError::io(app, &err))?;
    let job = SeparationJob {
        app_root: &app_root,
        directory,
        tools,
    };

    // The app executable takes as long as all prebuilt frameworks together, so it gets a thread.
    let (first, rest) = binaries.split_at(binaries.len().min(1));
    let mut results = Vec::with_capacity(binaries.len());
    std::thread::scope(|scope| {
        let frameworks = scope.spawn(|| job.run_all(rest));
        results.extend(job.run_all(first));
        results.extend(frameworks.join().unwrap_or_default());
    });
    if results.len() != binaries.len() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            "separating the debug symbols of the embedded frameworks stopped unexpectedly",
        ));
    }

    let mut report = DebugSymbolsReport {
        directory: directory.to_path_buf(),
        bundles: Vec::new(),
        bytes_removed: 0,
        unstripped: Vec::new(),
    };
    for ((binary, _), result) in binaries.into_iter().zip(results) {
        match result {
            Ok((bundle, bytes)) => {
                report.bundles.push(bundle);
                report.bytes_removed = report.bytes_removed.saturating_add(bytes);
            }
            Err(reason) => report.unstripped.push(UnstrippedBinary { binary, reason }),
        }
    }
    if report.bundles.is_empty() {
        // Fails, as it should, when the directory holds symbols of an earlier release.
        drop(fs::remove_dir(directory));
    }
    Ok(report)
}

type Separated = Result<(DebugSymbolBundle, u64), String>;

struct SeparationJob<'a> {
    app_root: &'a Path,
    directory: &'a Path,
    tools: &'a SymbolTools,
}

impl SeparationJob<'_> {
    fn run_all(&self, binaries: &[(String, PathBuf)]) -> Vec<Separated> {
        binaries
            .iter()
            .map(|(label, path)| self.run(label, path))
            .collect()
    }

    fn run(&self, label: &str, binary: &Path) -> Separated {
        let real = fs::canonicalize(binary).map_err(|err| err.to_string())?;
        if binary.is_symlink() || !real.starts_with(self.app_root) {
            return Err("it is a link".to_owned());
        }
        let built = inspect(binary)?;
        let signed = built
            .has_code_signature
            .then(|| fs::read(binary).map_err(|err| err.to_string()))
            .transpose()?;
        if signed
            .as_deref()
            .is_some_and(|bytes| !has_restorable_adhoc_signature(bytes))
        {
            return Err("it is already signed, and stripping would break the signature".to_owned());
        }
        let uuid = built.uuid.ok_or("it has no UUID to match symbols with")?;
        let is_app = !label.contains('/');

        let path = self.directory.join(dsym_name(self.app_root, label));
        let dwarf_name = binary.file_name().ok_or("it has no name")?;
        let dwarf = Path::new("Contents/Resources/DWARF").join(dwarf_name);
        let inputs = self.symbol_inputs(binary);
        let reusable = inputs
            .as_ref()
            .is_some_and(|inputs| is_reusable(&path, &dwarf, inputs, &uuid));
        let fresh = if reusable {
            None
        } else {
            Some(self.write_symbols(binary, &dwarf, inputs.as_ref(), &uuid)?)
        };

        // Stage each result beside its destination, so both renames stay on one filesystem.
        let strip_stage = StagingDir::create(self.app_root).map_err(|err| message(&err))?;
        let stripped = strip_stage.path().join("stripped");
        self.strip(binary, &stripped, is_app, signed.as_deref())?;
        if inspect(&stripped)?.uuid.as_deref() != Some(uuid.as_str()) {
            return Err("llvm-objcopy changed the binary's UUID".to_owned());
        }
        let (size_before, mode) = fs::metadata(binary)
            .map(|meta| (meta.len(), meta.permissions()))
            .map_err(|err| err.to_string())?;
        fs::set_permissions(&stripped, mode).map_err(|err| err.to_string())?;
        let size_after = fs::metadata(&stripped)
            .map_err(|err| err.to_string())?
            .len();

        let source_lines = match fresh {
            None => true,
            Some(fresh) => fresh.publish(&path, &dwarf)?,
        };
        fs::rename(&stripped, binary).map_err(|err| err.to_string())?;
        Ok((
            DebugSymbolBundle {
                binary: label.to_owned(),
                path,
                uuid,
                source_lines,
            },
            size_before.saturating_sub(size_after),
        ))
    }

    /// Runs `dsymutil` in a staging directory beside the destination and checks its result.
    fn write_symbols(
        &self,
        binary: &Path,
        dwarf: &Path,
        inputs: Option<&SymbolInputs>,
        uuid: &str,
    ) -> Result<StagedSymbols, String> {
        let stage = StagingDir::create(self.directory).map_err(|err| message(&err))?;
        let dsym = stage.path().join("symbols.dSYM");
        run_tool(&self.tools.dsymutil, &[binary, Path::new("-o"), &dsym])?;
        let symbols = inspect(&dsym.join(dwarf))?;
        if symbols.uuid.as_deref() != Some(uuid) {
            return Err("dsymutil wrote symbols for a different binary".to_owned());
        }
        // The record travels in the bundle, so one rename publishes both. Without it the next
        // release only runs dsymutil again.
        if symbols.has_debug_info
            && let Some(inputs) = inputs
            // Another build can replace the object files while dsymutil reads them.
            && self.object_identities(binary).as_ref() == Some(&inputs.objects)
            && let Some(record) = record_of(&dsym, dwarf, inputs)
        {
            drop(fs::write(dsym.join(RECORD_FILE), record));
        }
        Ok(StagedSymbols {
            _stage: stage,
            dsym,
            symbols,
        })
    }

    /// Describes everything that decides the source lines in the `.dSYM` of `binary`: its content,
    /// `dsymutil`, and every object file it names. `None` when there are no object files to read.
    fn symbol_inputs(&self, binary: &Path) -> Option<SymbolInputs> {
        let objects = self.object_identities(binary)?;
        let binary = sha256_file_streaming(binary).ok()?;
        Some(SymbolInputs { binary, objects })
    }

    /// Digest of the identities of `dsymutil` and of the object files `binary` names. Those files
    /// have hundreds of megabytes, too many to read for every release.
    fn object_identities(&self, binary: &Path) -> Option<String> {
        use sha2::Digest as _;

        let mut hasher = sha2::Sha256::new();
        hasher.update(file_identity(&self.tools.dsymutil)?);
        let mut found = false;
        for object in debug_object_files(binary).ok()? {
            hasher.update(object.as_os_str().as_encoded_bytes());
            // Prebuilt libraries come without their object files, and dsymutil skips those.
            let identity = file_identity(&object);
            found |= identity.is_some();
            hasher.update(identity.unwrap_or_else(|| "\0absent\n".to_owned()));
        }
        found.then(|| format!("{:x}", hasher.finalize()))
    }

    /// Writes `binary` without its debug symbols to `stripped`. `signed` holds the original bytes
    /// of an ad-hoc signed binary, whose signature `llvm-objcopy` replaces by a bare one.
    fn strip(
        &self,
        binary: &Path,
        stripped: &Path,
        is_app: bool,
        signed: Option<&[u8]>,
    ) -> Result<(), String> {
        let strip_flags: &[&str] = if is_app {
            &["--strip-all"]
        } else {
            // Other binaries link against a framework's exported names.
            &["--strip-debug", "--discard-all"]
        };
        let mut args: Vec<&Path> = strip_flags.iter().map(Path::new).collect();
        args.extend([binary, stripped]);
        run_tool(&self.tools.objcopy, &args)?;
        let Some(original) = signed else {
            return Ok(());
        };
        let bare = fs::read(stripped).map_err(|err| err.to_string())?;
        let restored = restore_adhoc_signature(original, &bare).map_err(|err| message(&err))?;
        fs::write(stripped, restored).map_err(|err| err.to_string())
    }
}

/// What a `.dSYM` was made from, see [`SeparationJob::symbol_inputs`].
struct SymbolInputs {
    binary: String,
    objects: String,
}

/// A checked `.dSYM` that is not in its place yet.
struct StagedSymbols {
    /// Removes the staged files when dropped.
    _stage: StagingDir,
    dsym: PathBuf,
    symbols: MachOInspection,
}

impl StagedSymbols {
    /// Moves the bundle to `path` and returns whether the symbols there have source lines.
    fn publish(self, path: &Path, dwarf: &Path) -> Result<bool, String> {
        // The object files of an app from the build cache can be gone. Keep earlier, better symbols.
        if !self.symbols.has_debug_info
            && inspect(&path.join(dwarf))
                .is_ok_and(|old| old.uuid == self.symbols.uuid && old.has_debug_info)
        {
            return Ok(true);
        }
        replace_dsym(&self.dsym, path)?;
        Ok(self.symbols.has_debug_info)
    }
}

/// Returns whether the `.dSYM` at `path` is complete, unchanged, and made from `inputs`.
fn is_reusable(path: &Path, dwarf: &Path, inputs: &SymbolInputs, uuid: &str) -> bool {
    let record = path.join(RECORD_FILE);
    let dwarf_path = path.join(dwarf);
    let linked = [&record, &dwarf_path]
        .into_iter()
        .flat_map(|file| file.ancestors().take_while(|part| part.starts_with(path)))
        .any(Path::is_symlink);
    if linked
        || !inspect(&dwarf_path)
            .is_ok_and(|old| old.uuid.as_deref() == Some(uuid) && old.has_debug_info)
    {
        return false;
    }
    let mut recorded = String::new();
    fs::File::open(&record)
        .and_then(|file| file.take(RECORD_BYTES_MAX).read_to_string(&mut recorded))
        .is_ok()
        && record_of(path, dwarf, inputs).is_some_and(|expected| expected == recorded)
}

/// Text of the record for the bundle at `dsym`. It does not depend on where the bundle is.
fn record_of(dsym: &Path, dwarf: &Path, inputs: &SymbolInputs) -> Option<String> {
    let plist = file_identity(&dsym.join("Contents/Info.plist"))?;
    let dwarf = file_identity(&dsym.join(dwarf))?;
    let SymbolInputs { binary, objects } = inputs;
    Some(format!(
        "{RECORD_HEADER}\nbinary {binary}\nobjects {objects}\nInfo.plist{plist}symbols{dwarf}"
    ))
}

/// Identifies one version of a file without reading it. Any write changes the last value, the
/// change time, which programs cannot set.
fn file_identity(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = fs::metadata(path).ok()?;
    Some(format!(
        " {} {} {} {}.{:09} {}.{:09}\n",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    ))
}

fn inspect(path: &Path) -> Result<MachOInspection, String> {
    inspect_macho_file(path, false).map_err(|err| message(&err))
}

fn message(err: &XdevError) -> String {
    err.message().to_owned()
}

/// Names a `.dSYM` as Xcode does: `App.app.dSYM`, `Kit.framework.dSYM`, `lib.dylib.dSYM`,
/// `Widgets.appex.dSYM`.
fn dsym_name(app_root: &Path, label: &str) -> String {
    let owner = label.split('/').nth(1).map_or_else(
        || {
            app_root.file_name().map_or_else(
                || label.to_owned(),
                |name| name.to_string_lossy().into_owned(),
            )
        },
        str::to_owned,
    );
    format!("{owner}.dSYM")
}

fn replace_dsym(staged: &Path, dest: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(dest).map_err(|err| err.to_string())?,
        Ok(_) => return Err(format!("{} is in the way", dest.display())),
        Err(_) => {}
    }
    fs::rename(staged, dest).map_err(|err| err.to_string())
}

/// Runs a tool quietly: `dsymutil` prints one warning per object file a prebuilt framework lacks.
fn run_tool(program: &Path, args: &[&Path]) -> Result<(), String> {
    let name = program
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let output = Command::new(program)
        .args(args)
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
        .find(|line| line.contains("error"))
        .or_else(|| stderr.lines().next())
        .unwrap_or_default()
        .chars()
        .take(TOOL_MESSAGE_CHARS_MAX)
        .collect();
    Err(format!("{name} failed ({}): {detail}", output.status))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::*;

    const UUID_A: [u8; 16] = [0xAA; 16];

    /// A thin arm64 Mach-O with a UUID and, on request, a signature or a `__debug_info` section.
    fn macho(uuid: Option<[u8; 16]>, signed: bool, debug_info: bool, tail: &str) -> Vec<u8> {
        let mut commands: Vec<Vec<u8>> = Vec::new();
        if let Some(uuid) = uuid {
            let mut command = [0x1bu32.to_le_bytes(), 24u32.to_le_bytes()].concat();
            command.extend_from_slice(&uuid);
            commands.push(command);
        }
        if signed {
            commands.push([0x1du32, 16, 0, 64].map(u32::to_le_bytes).concat());
        }
        if debug_info {
            let mut command = [0x19u32.to_le_bytes(), 152u32.to_le_bytes()].concat();
            command.resize(152, 0);
            command[64] = 1;
            command[72..84].copy_from_slice(b"__debug_info");
            command[72 + 40] = 9;
            commands.push(command);
        }
        let count = u32::try_from(commands.len()).unwrap();
        let body = commands.concat();
        let size = u32::try_from(body.len()).unwrap();
        let mut out = [0xfeed_facfu32, 0x0100_000c, 0, 2, count, size, 0, 0]
            .map(u32::to_le_bytes)
            .concat();
        out.extend_from_slice(&body);
        out.extend_from_slice(tail.as_bytes());
        out
    }

    fn write_tool(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\nset -e\n{body}\n")).unwrap();
        crate::test_support::make_executable(path).unwrap();
    }

    struct Fixture {
        dir: TempDir,
        app: PathBuf,
        symbols: PathBuf,
        tools: SymbolTools,
    }

    /// `Demo.app` with one framework and stand-ins for both tools: `dsymutil` copies `dwarf`, and
    /// `llvm-objcopy` drops everything after the marker `SYMBOLS`, logging its flags.
    fn fixture(executable: &[u8], dwarf: &[u8]) -> Fixture {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        let kit = app.join("Frameworks/Kit.framework");
        fs::create_dir_all(&kit).unwrap();
        fs::write(app.join("Demo"), executable).unwrap();
        fs::set_permissions(app.join("Demo"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            kit.join("Kit"),
            macho(Some(UUID_A), false, false, "codeSYMBOLS"),
        )
        .unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::write(dir.path().join("dwarf"), dwarf).unwrap();
        let tools = SymbolTools {
            dsymutil: bin.join("dsymutil"),
            objcopy: bin.join("llvm-objcopy"),
        };
        write_tool(
            &tools.dsymutil,
            &format!(
                "echo 'warning: no object file' >&2\nmkdir -p \"$3/Contents/Resources/DWARF\"\n\
                 basename \"$1\" >> '{}'\necho plist > \"$3/Contents/Info.plist\"\n\
                 cp '{}' \"$3/Contents/Resources/DWARF/$(basename \"$1\")\"",
                dir.path().join("dsymutil.log").display(),
                dir.path().join("dwarf").display()
            ),
        );
        write_tool(
            &tools.objcopy,
            &format!(
                "for last do previous=$input; input=$last; done\n\
                 echo \"$*\" >> '{}'\n\
                 size=$(grep -abo SYMBOLS \"$previous\" | cut -d: -f1)\n\
                 head -c \"$size\" \"$previous\" > \"$input\"",
                dir.path().join("objcopy.log").display()
            ),
        );
        let symbols = dir.path().join("Demo.dSYMs");
        Fixture {
            dir,
            app,
            symbols,
            tools,
        }
    }

    fn separate(fixture: &Fixture) -> DebugSymbolsReport {
        separate_debug_symbols(&fixture.app, "Demo", &fixture.symbols, &fixture.tools).unwrap()
    }

    #[test]
    fn writes_a_dsym_for_every_binary_and_strips_it() {
        let built = macho(Some(UUID_A), false, false, "codeSYMBOLS");
        let fixture = fixture(&built, &macho(Some(UUID_A), false, true, ""));
        let report = separate(&fixture);

        assert_eq!(report.unstripped, []);
        assert_eq!(report.bytes_removed, 14);
        assert_eq!(
            report
                .bundles
                .iter()
                .map(|bundle| (bundle.binary.as_str(), bundle.path.clone()))
                .collect::<Vec<_>>(),
            [
                ("Demo", fixture.symbols.join("Demo.app.dSYM")),
                (
                    "Frameworks/Kit.framework/Kit",
                    fixture.symbols.join("Kit.framework.dSYM")
                ),
            ]
        );
        assert!(report.bundles.iter().all(|bundle| bundle.source_lines));
        assert_eq!(report.bundles[0].uuid, "AA".repeat(16));
        let stripped = fs::read(fixture.app.join("Demo")).unwrap();
        assert!(stripped.ends_with(b"code"));
        let mode = fs::metadata(fixture.app.join("Demo"))
            .unwrap()
            .permissions();
        assert_eq!(mode.mode() & 0o777, 0o755);

        // The framework keeps its exported names, and no staging directory is left behind.
        let log = fs::read_to_string(fixture.dir.path().join("objcopy.log")).unwrap();
        assert_eq!(log.matches("--strip-all").count(), 1, "{log}");
        assert_eq!(
            log.matches("--strip-debug --discard-all").count(),
            1,
            "{log}"
        );
        assert_eq!(fs::read_dir(&fixture.symbols).unwrap().count(), 2);
        assert_eq!(fs::read_dir(&fixture.app).unwrap().count(), 2);
    }

    #[test]
    fn leaves_signed_and_unidentified_binaries_alone() {
        for (uuid, signed, expected) in [
            (Some(UUID_A), true, "already signed"),
            (None, false, "no UUID"),
        ] {
            let built = macho(uuid, signed, false, "codeSYMBOLS");
            let fixture = fixture(&built, &macho(Some(UUID_A), false, false, ""));
            let report = separate(&fixture);
            assert_eq!(report.unstripped.len(), 1);
            assert!(report.unstripped[0].reason.contains(expected));
            assert_eq!(fs::read(fixture.app.join("Demo")).unwrap(), built);
            assert!(!fixture.symbols.join("Demo.app.dSYM").exists());
            assert_eq!(report.bundles.len(), 1);
        }
    }

    #[test]
    fn keeps_the_symbols_in_the_app_when_the_dsym_is_unusable() {
        let built = macho(Some(UUID_A), false, false, "codeSYMBOLS");
        let other = fixture(&built, &macho(Some([0xBB; 16]), false, true, ""));
        let report = separate(&other);
        assert_eq!(report.bundles, []);
        assert!(report.unstripped[0].reason.contains("different binary"));
        assert_eq!(fs::read(other.app.join("Demo")).unwrap(), built);

        let failing = fixture(&built, b"");
        write_tool(
            &failing.tools.dsymutil,
            "echo 'error: out of space' >&2; exit 3",
        );
        let report = separate(&failing);
        assert!(report.unstripped[0].reason.contains("error: out of space"));
        assert_eq!(fs::read(failing.app.join("Demo")).unwrap(), built);
        assert!(!failing.symbols.exists());
    }

    #[test]
    fn a_cached_app_keeps_the_source_lines_of_its_first_dsym() {
        let built = macho(Some(UUID_A), false, false, "codeSYMBOLS");
        let fixture = fixture(&built, &macho(Some(UUID_A), false, true, ""));
        separate(&fixture);

        // Same build again, but its object files are gone.
        fs::write(fixture.app.join("Demo"), &built).unwrap();
        fs::write(
            fixture.dir.path().join("dwarf"),
            macho(Some(UUID_A), false, false, ""),
        )
        .unwrap();
        let again = separate(&fixture);
        assert!(again.bundles[0].source_lines);

        // Symbols of a different build are replaced.
        let next = [0xCC; 16];
        fs::write(
            fixture.app.join("Demo"),
            macho(Some(next), false, false, "codeSYMBOLS"),
        )
        .unwrap();
        fs::write(
            fixture.dir.path().join("dwarf"),
            macho(Some(next), false, false, ""),
        )
        .unwrap();
        let replaced = separate(&fixture);
        assert_eq!(replaced.bundles[0].uuid, "CC".repeat(16));
        assert!(!replaced.bundles[0].source_lines);
    }

    /// A Mach-O with [`UUID_A`] whose debug info is in `objects`.
    fn macho_linked_from(objects: &[&Path]) -> Vec<u8> {
        let mut strings = vec![0u8];
        let mut entries = Vec::new();
        for object in objects {
            entries.extend(u32::try_from(strings.len()).unwrap().to_le_bytes());
            entries.extend([0x66, 0, 1, 0]);
            entries.extend([0; 8]);
            strings.extend(format!("{}(member.o)\0", object.display()).into_bytes());
        }
        let entries_at = 80 + u32::try_from(strings.len()).unwrap();
        let count = u32::try_from(objects.len()).unwrap();
        let mut out = [0xfeed_facfu32, 0x0100_000c, 0, 2, 2, 48, 0, 0, 0x1b, 24]
            .map(u32::to_le_bytes)
            .concat();
        out.extend(UUID_A);
        out.extend(
            [2, 24, entries_at, count, 80, entries_at - 80]
                .map(u32::to_le_bytes)
                .concat(),
        );
        out.extend(strings);
        out.extend(entries);
        out.extend(b"codeSYMBOLS");
        out
    }

    /// An app linked from one archive, released once.
    fn released_once() -> (Fixture, Vec<u8>, PathBuf) {
        let fixture = fixture(b"", &macho(Some(UUID_A), false, true, "lines 1"));
        let archive = fixture.dir.path().join("libKit.a");
        fs::write(&archive, "lines 1").unwrap();
        let built = macho_linked_from(&[&archive]);
        fs::write(fixture.app.join("Demo"), &built).unwrap();
        assert_eq!(separate(&fixture).unstripped, []);
        assert_eq!(dsymutil_runs(&fixture), 1);
        (fixture, built, archive)
    }

    /// Writes other content of any size to an existing file, as a later build would.
    fn rewrite(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        // File times can be too coarse to tell two writes in one test apart.
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
    }

    fn dsymutil_runs(fixture: &Fixture) -> usize {
        let log = fs::read_to_string(fixture.dir.path().join("dsymutil.log")).unwrap();
        log.lines().filter(|name| *name == "Demo").count()
    }

    /// Releases a fresh copy of the same app again.
    fn release_again(fixture: &Fixture, built: &[u8]) -> DebugSymbolsReport {
        fs::write(fixture.app.join("Demo"), built).unwrap();
        let kit = fixture.app.join("Frameworks/Kit.framework/Kit");
        fs::write(kit, macho(Some(UUID_A), false, false, "codeSYMBOLS")).unwrap();
        separate(fixture)
    }

    #[test]
    fn an_unchanged_executable_reuses_its_dsym() {
        let (fixture, built, _) = released_once();
        let dsym = fixture.symbols.join("Demo.app.dSYM");
        // Reuse needs no room beside the symbols, so a read-only directory is fine.
        let read_only = |mode| {
            fs::set_permissions(&fixture.symbols, fs::Permissions::from_mode(mode)).unwrap();
        };
        read_only(0o555);
        let report = release_again(&fixture, &built);
        read_only(0o755);

        assert_eq!(dsymutil_runs(&fixture), 1);
        assert_eq!(report.bundles[0].path, dsym);
        assert_eq!(report.bundles[0].uuid, "AA".repeat(16));
        assert!(report.bundles[0].source_lines);
        let stripped = fs::read(fixture.app.join("Demo")).unwrap();
        assert!(stripped.ends_with(b"code"));
    }

    #[test]
    fn moved_source_lines_are_never_answered_from_an_old_dsym() {
        let (fixture, built, archive) = released_once();
        // The linker writes the same executable and UUID when only line numbers change.
        rewrite(&archive, b"lines 2");
        let moved = macho(Some(UUID_A), false, true, "lines 2");
        fs::write(fixture.dir.path().join("dwarf"), &moved).unwrap();
        release_again(&fixture, &built);
        assert_eq!(dsymutil_runs(&fixture), 2);
        let dwarf = fixture
            .symbols
            .join("Demo.app.dSYM/Contents/Resources/DWARF/Demo");
        assert_eq!(fs::read(dwarf).unwrap(), moved);

        // A deleted archive also counts as a change, and the better symbols stay.
        fs::remove_file(&archive).unwrap();
        let empty = macho(Some(UUID_A), false, false, "");
        fs::write(fixture.dir.path().join("dwarf"), empty).unwrap();
        assert!(release_again(&fixture, &built).bundles[0].source_lines);
        assert_eq!(dsymutil_runs(&fixture), 3);
    }

    /// Replaces `path` by a link to its moved content.
    fn replace_by_link(path: &Path) {
        let moved = path.with_extension("moved");
        fs::rename(path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, path).unwrap();
    }

    #[test]
    fn a_damaged_or_foreign_dsym_is_written_again() {
        type Damage = fn(&Path);
        const DWARF: &str = "Contents/Resources/DWARF/Demo";
        let damages: [(&str, Damage); 9] = [
            ("truncated symbols", |dsym| {
                let bytes = fs::read(dsym.join(DWARF)).unwrap();
                fs::write(dsym.join(DWARF), &bytes[..bytes.len() - 1]).unwrap();
            }),
            ("symbols of another build with this UUID", |dsym| {
                let other = macho(Some(UUID_A), false, true, "lines 9");
                rewrite(&dsym.join(DWARF), &other);
            }),
            ("symbols with another UUID", |dsym| {
                let other = macho(Some([0xBB; 16]), false, true, "lines 1");
                rewrite(&dsym.join(DWARF), &other);
            }),
            ("no symbols", |dsym| {
                fs::remove_file(dsym.join(DWARF)).unwrap();
            }),
            ("no property list", |dsym| {
                fs::remove_file(dsym.join("Contents/Info.plist")).unwrap();
            }),
            ("no record", |dsym| {
                fs::remove_file(dsym.join(RECORD_FILE)).unwrap();
            }),
            ("truncated record", |dsym| {
                let bytes = fs::read(dsym.join(RECORD_FILE)).unwrap();
                fs::write(dsym.join(RECORD_FILE), &bytes[..bytes.len() - 9]).unwrap();
            }),
            ("linked symbols", |dsym| replace_by_link(&dsym.join(DWARF))),
            ("linked directory", |dsym| {
                replace_by_link(&dsym.join("Contents"));
            }),
        ];
        for (name, damage) in damages {
            let (fixture, built, _) = released_once();
            let dsym = fixture.symbols.join("Demo.app.dSYM");
            damage(&dsym);
            let report = release_again(&fixture, &built);
            assert_eq!(report.unstripped, [], "{name}");
            assert_eq!(dsymutil_runs(&fixture), 2, "{name}");
            assert!(!dsym.join("Contents").is_symlink(), "{name}");
            assert_eq!(
                fs::read(dsym.join(DWARF)).unwrap(),
                macho(Some(UUID_A), false, true, "lines 1"),
                "{name}"
            );
            // The new bundle is reusable again.
            release_again(&fixture, &built);
            assert_eq!(dsymutil_runs(&fixture), 2, "{name}");
        }
    }

    #[test]
    fn symbols_of_another_dsymutil_or_without_a_fixed_input_are_not_reused() {
        let (fixture, built, archive) = released_once();
        let tool = fs::read_to_string(&fixture.tools.dsymutil).unwrap();
        rewrite(
            &fixture.tools.dsymutil,
            format!("{tool}# next\n").as_bytes(),
        );
        release_again(&fixture, &built);
        assert_eq!(dsymutil_runs(&fixture), 2);

        // The archive changes while dsymutil reads it, so nobody knows which lines it saw.
        let racing = format!("{tool}echo more >> '{}'\n", archive.display());
        rewrite(&fixture.tools.dsymutil, racing.as_bytes());
        release_again(&fixture, &built);
        rewrite(&fixture.tools.dsymutil, tool.as_bytes());
        let record = fixture.symbols.join("Demo.app.dSYM").join(RECORD_FILE);
        assert!(!record.exists());
        release_again(&fixture, &built);
        assert_eq!(dsymutil_runs(&fixture), 4);
        assert!(record.is_file());
    }

    #[test]
    fn refuses_linked_binaries_and_a_linked_symbols_directory() {
        let built = macho(Some(UUID_A), false, false, "codeSYMBOLS");
        let fixture = fixture(&built, &macho(Some(UUID_A), false, true, ""));
        let outside = fixture.dir.path().join("outside");
        fs::write(&outside, &built).unwrap();
        let kit = fixture.app.join("Frameworks/Kit.framework/Kit");
        fs::remove_file(&kit).unwrap();
        std::os::unix::fs::symlink(&outside, &kit).unwrap();
        let report = separate(&fixture);
        assert_eq!(report.unstripped[0].reason, "it is a link");
        assert_eq!(fs::read(&outside).unwrap(), built);

        let linked = fixture.dir.path().join("linked.dSYMs");
        std::os::unix::fs::symlink(fixture.dir.path(), &linked).unwrap();
        assert!(separate_debug_symbols(&fixture.app, "Demo", &linked, &fixture.tools).is_err());
    }

    /// A signable arm64 Mach-O with a UUID and `__TEXT` and `__LINKEDIT` segments.
    pub(crate) fn signable_macho() -> Vec<u8> {
        let segment = |name: &[u8], offset: u64, size: u64| {
            let mut command = [0x19u32, 72].map(u32::to_le_bytes).concat();
            command.resize(72, 0);
            command[8..8 + name.len()].copy_from_slice(name);
            command[24..32].copy_from_slice(&offset.to_le_bytes());
            command[32..40].copy_from_slice(&4096u64.to_le_bytes());
            command[40..48].copy_from_slice(&offset.to_le_bytes());
            command[48..56].copy_from_slice(&size.to_le_bytes());
            command
        };
        let mut body = [0x1bu32, 24].map(u32::to_le_bytes).concat();
        body.extend(UUID_A);
        body.extend(segment(b"__TEXT", 0, 4096));
        body.extend(segment(b"__LINKEDIT", 4096, 64));
        let size = u32::try_from(body.len()).unwrap();
        let mut bytes = [0xfeed_facfu32, 0x0100_000c, 0, 2, 3, size, 0, 0]
            .map(u32::to_le_bytes)
            .concat();
        bytes.extend(body);
        bytes.resize(4096 + 64, 0);
        bytes
    }

    #[test]
    fn stripping_an_adhoc_signed_extension_keeps_its_entitlements() {
        use xdev_core::codesign::{
            SimulatorEntitlements, adhoc_sign_macho_bytes, adhoc_sign_macho_bytes_with_entitlements,
        };

        let built = macho(Some(UUID_A), false, false, "codeSYMBOLS");
        let fixture = fixture(&built, &macho(Some(UUID_A), false, true, ""));
        let entitlements = SimulatorEntitlements::for_bundle_id("dev.demo.app.widgets");
        let unsigned = signable_macho();
        let (signed, _, _) = adhoc_sign_macho_bytes_with_entitlements(
            &unsigned,
            "dev.demo.app.widgets",
            None,
            Some(&entitlements),
        )
        .unwrap();
        let appex = fixture.app.join("PlugIns/Widgets.appex");
        fs::create_dir_all(&appex).unwrap();
        fs::write(appex.join("Widgets"), &signed).unwrap();
        let (bare, _, _) = adhoc_sign_macho_bytes(&unsigned, "bare", None).unwrap();
        let bare_path = fixture.dir.path().join("bare");
        fs::write(&bare_path, &bare).unwrap();
        write_tool(
            &fixture.tools.objcopy,
            &format!(
                "for last do output=$last; done\ncp '{}' \"$output\"",
                bare_path.display()
            ),
        );
        let report = separate(&fixture);

        assert_eq!(report.unstripped, []);
        assert_eq!(
            report.bundles[2].path,
            fixture.symbols.join("Widgets.appex.dSYM")
        );
        assert_eq!(fs::read(appex.join("Widgets")).unwrap(), signed);
    }
}
