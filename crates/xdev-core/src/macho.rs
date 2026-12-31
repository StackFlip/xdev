//! Pure-Rust, zero-`unsafe` Mach-O 64-bit / Universal binary inspector for Link Verification Gates.
//!
//! Reads only headers, load commands (`LC_LOAD_DYLIB`, `LC_LOAD_WEAK_DYLIB`, `LC_REEXPORT_DYLIB`,
//! `LC_RPATH`), and `LC_SYMTAB` symbol tables via bounded seeks so multi-hundred-megabyte `.app`
//! executables are verified in milliseconds with zero external `llvm-objdump` or `llvm-nm` tools.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::app_extension::{AppExtensionBundle, app_extension_bundles};
use crate::error::{ErrorCode, XdevError};

const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC_BE: u32 = 0xcafe_babe;
const FAT_CIGAM_LE: u32 = 0xbeba_feca;
const AR_ARCHIVE_MAGIC: &[u8; 8] = b"!<arch>\n";
pub const CPU_TYPE_X86_64: u32 = 0x0100_0007;
pub const CPU_TYPE_ARM64: u32 = 0x0100_000c;

const LC_SYMTAB: u32 = 0x0000_0002;
const LC_LOAD_DYLIB: u32 = 0x0000_000c;
const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
const LC_SEGMENT_64: u32 = 0x0000_0019;
const LC_UUID: u32 = 0x0000_001b;
const LC_CODE_SIGNATURE: u32 = 0x0000_001d;
const LC_RPATH: u32 = 0x8000_001c;
const LC_REEXPORT_DYLIB: u32 = 0x8000_001f;
const LC_BUILD_VERSION: u32 = 0x0000_0032;

const N_EXT: u8 = 0x01;
const N_STAB: u8 = 0xe0;
const N_TYPE: u8 = 0x0e;
const N_UNDF: u8 = 0x00;
/// Debugging entry that names the object file a part of the binary was linked from.
const N_OSO: u8 = 0x66;
/// Debugging entry that names a Swift module file, which `dsymutil` copies into the `.dSYM`.
const N_AST: u8 = 0x32;

/// Maximum load-commands table bytes read from a Mach-O header (8 MiB).
const LOAD_COMMANDS_BYTES_MAX: usize = 8 * 1024 * 1024;

/// Maximum fat archive slice entries scanned.
const FAT_ARCHS_MAX: usize = 32;

/// Maximum `nlist_64` symbols inspected from a single Mach-O binary (4 million).
const SYMBOLS_COUNT_MAX: usize = 4_000_000;

/// Maximum string table bytes read from `LC_SYMTAB` (128 MiB).
const STR_TABLE_BYTES_MAX: usize = 128 * 1024 * 1024;

/// Symbol table offset, symbol count, string table offset, and string table size.
type SymtabLocation = (u32, u32, u32, u32);

/// Parsed Mach-O load-command dependencies and symbol summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct MachOInspection {
    /// CPU architecture encoded in `mach_header_64.cputype`.
    pub cputype: u32,
    /// Target platform encoded by `LC_BUILD_VERSION` (`ios_device`, `ios_simulator`, `macos`).
    pub platform: Option<String>,
    /// SDK version encoded by `LC_BUILD_VERSION` (for example `"27.0"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_version: Option<String>,
    /// True when `LC_CODE_SIGNATURE` is present with non-zero signature payload size.
    pub has_code_signature: bool,
    /// `LC_UUID` as uppercase hexadecimal digits, the value that pairs a binary with its `.dSYM`.
    #[serde(skip)]
    pub uuid: Option<String>,
    /// True when a non-empty `__debug_info` section is present, which only a `.dSYM` with source
    /// lines has.
    #[serde(skip)]
    pub has_debug_info: bool,
    /// Size of the `__TEXT,__text` section, zero when the linker stripped all code.
    #[serde(skip)]
    pub text_bytes: u64,
    /// True when the linker placed entitlements in `__TEXT,__entitlements`, where a simulator reads
    /// them.
    #[serde(skip)]
    pub has_entitlements_section: bool,
    /// Dynamic libraries required by `LC_LOAD_DYLIB` and `LC_REEXPORT_DYLIB`.
    pub required_dylibs: Vec<String>,
    /// Weakly linked dynamic libraries (`LC_LOAD_WEAK_DYLIB`).
    pub weak_dylibs: Vec<String>,
    /// Search paths declared via `LC_RPATH`.
    pub rpaths: Vec<String>,
    /// Defined external symbol names (`N_EXT` set, `N_TYPE != N_UNDF`).
    pub defined_external_symbols: BTreeSet<String>,
    /// Undefined external symbol names (`N_EXT` set, `N_TYPE == N_UNDF`).
    pub undefined_symbols: BTreeSet<String>,
}

/// Output of the `@rpath` embedded-framework Link Verification Gate.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RpathAuditReport {
    /// Platform reported by the main app binary's `LC_BUILD_VERSION`.
    pub platform: Option<String>,
    /// SDK version reported by the main app binary's `LC_BUILD_VERSION` (for example `"27.0"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_version: Option<String>,
    /// Number of Mach-O binaries inspected (app executable, App Extensions, embedded frameworks).
    pub binaries_checked: usize,
    /// Missing `@rpath/...` dependencies or missing `LC_RPATH` entries that would abort in `dyld`.
    pub missing_libraries: Vec<String>,
}

/// Output of the React Native Fabric component class Link Verification Gate.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FabricAuditReport {
    /// Total Fabric component classes referenced by `RCTThirdPartyComponentsProvider.mm`.
    pub classes_checked: usize,
    /// Component class names missing `_OBJC_CLASS_$_<Name>` in the linked executable.
    pub missing_classes: Vec<String>,
}

/// Output of the `ExpoModulesCore` -> `ExpoModulesJSI` ABI verification gate.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ExpoJsiAbiReport {
    /// Undefined `14ExpoModulesJSI` symbols required by prebuilt `ExpoModulesCore`.
    pub imports_checked: usize,
    /// Total defined external symbols exported by `ExpoModulesJSI`.
    pub exports_found: usize,
    /// Any required symbols absent from `ExpoModulesJSI`.
    pub missing_symbols: Vec<String>,
}

/// Inspects a Mach-O 64-bit or Universal/Fat binary file on disk without loading its full body.
///
/// # Errors
///
/// Returns [`XdevError`] when the file cannot be read, is not a valid 64-bit Mach-O / fat archive,
/// or violates header bounds.
pub fn inspect_macho_file(
    path: &Path,
    include_symbols: bool,
) -> Result<MachOInspection, XdevError> {
    inspect_macho_file_for_cputype(path, None, include_symbols)
}

/// Inspects a specific CPU architecture slice (when `preferred_cputype` is `Some`) inside a
/// thin 64-bit Mach-O or Universal/Fat binary file on disk.
///
/// # Errors
///
/// Returns [`XdevError`] when the file cannot be read, lacks the requested `preferred_cputype`
/// slice in a Universal/Fat archive, or violates header bounds.
pub fn inspect_macho_file_for_cputype(
    path: &Path,
    preferred_cputype: Option<u32>,
    include_symbols: bool,
) -> Result<MachOInspection, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let file_len = file
        .metadata()
        .map_err(|err| XdevError::io(path, &err))?
        .len();
    let slice_offset = locate_slice_offset(&mut file, file_len, preferred_cputype, path)?;
    let (mut inspection, symtab) = parse_macho_slice(&mut file, slice_offset, path)?;
    if include_symbols && let Some(location) = symtab {
        read_symtab(
            &mut file,
            slice_offset,
            file_len,
            location,
            path,
            |symbol| {
                if !symbol.external {
                    return;
                }
                if symbol.defined {
                    inspection
                        .defined_external_symbols
                        .insert(symbol.name.into_owned());
                } else {
                    inspection
                        .undefined_symbols
                        .insert(symbol.name.into_owned());
                }
            },
        )?;
    }
    Ok(inspection)
}

/// Lists the Swift types whose nominal type descriptor the `cputype` slice of a Mach-O binary
/// defines, as mangled names without the `$s` prefix.
///
/// Private types and every type of a release build have local symbols, which count too.
///
/// # Errors
///
/// Returns [`XdevError`] when the file cannot be read, lacks a `cputype` slice, or violates header
/// bounds.
pub fn defined_swift_types(path: &Path, cputype: u32) -> Result<BTreeSet<String>, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let file_len = file
        .metadata()
        .map_err(|err| XdevError::io(path, &err))?
        .len();
    let slice_offset = locate_slice_offset(&mut file, file_len, Some(cputype), path)?;
    let (_, symtab) = parse_macho_slice(&mut file, slice_offset, path)?;
    let mut types = BTreeSet::new();
    if let Some(location) = symtab {
        read_symtab(
            &mut file,
            slice_offset,
            file_len,
            location,
            path,
            |symbol| {
                let descriptor = symbol
                    .name
                    .strip_prefix("_$s")
                    .and_then(|name| name.strip_suffix("Mn"));
                if symbol.defined
                    && let Some(name) = descriptor
                {
                    types.insert(name.to_owned());
                }
            },
        )?;
    }
    Ok(types)
}

/// Lists the object files, static archives and Swift module files a thin Mach-O binary takes its
/// debug info from.
///
/// The linker records only their paths, so a change to line numbers alone changes these files and
/// neither the binary nor its `LC_UUID`.
///
/// # Errors
///
/// Returns [`XdevError`] when the file cannot be read, is a Universal/Fat binary, or violates
/// header bounds.
pub fn debug_object_files(path: &Path) -> Result<BTreeSet<PathBuf>, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let file_len = file
        .metadata()
        .map_err(|err| XdevError::io(path, &err))?
        .len();
    let (_, symtab) = parse_macho_slice(&mut file, 0, path)?;
    let mut objects = BTreeSet::new();
    if let Some(location) = symtab {
        read_nlists(&mut file, 0, file_len, location, path, |n_type, name| {
            if matches!(n_type, N_OSO | N_AST) && !name.is_empty() {
                // An archive member is written as `libKit.a(member.o)`.
                let archive = name
                    .strip_suffix(')')
                    .and_then(|name| name.rsplit_once('('))
                    .map(|(archive, _)| archive);
                objects.insert(PathBuf::from(archive.unwrap_or(&name)));
            }
        })?;
    }
    Ok(objects)
}

/// Verifies every `@rpath/...` required dylib across the main `.app` binary and all embedded
/// `.framework` binaries inside `<app_bundle>/Frameworks/`.
///
/// # Errors
///
/// Returns [`XdevError`] if the app executable is missing or unreadable, or if any Mach-O binary
/// cannot be parsed.
pub fn verify_app_rpath_dependencies(
    app_bundle_dir: &Path,
    executable_name: &str,
) -> Result<RpathAuditReport, XdevError> {
    verify_app_rpath_for_cpu(app_bundle_dir, executable_name, None)
}

/// Audits the requested CPU slice of the app, each embedded framework, and each App Extension
/// (`PlugIns/*.appex`) with its own frameworks.
///
/// An App Extension runs as its own process, so its `@rpath` dependencies must resolve through its
/// own `LC_RPATH` entries, and its executable must still hold code after dead stripping.
///
/// # Errors
///
/// Returns an error for unsafe paths, unreadable binaries or unavailable CPU slices.
pub fn verify_app_rpath_for_cpu(
    app_bundle_dir: &Path,
    executable_name: &str,
    requested_cpu: Option<u32>,
) -> Result<RpathAuditReport, XdevError> {
    let (binaries, canonical_fws) = bundle_binaries(app_bundle_dir, executable_name)?;
    let frameworks_dir = app_bundle_dir.join("Frameworks");
    let mut platform = None;
    let mut sdk_version = None;
    let mut main_cputype = requested_cpu;
    let mut main_has_frameworks_rpath = false;
    let mut missing = Vec::new();
    for (idx, (label, bin_path)) in binaries.iter().enumerate() {
        let is_main = idx == 0;
        if !is_main
            && !fs::canonicalize(bin_path).is_ok_and(|p| {
                canonical_fws
                    .as_ref()
                    .is_some_and(|root| p.starts_with(root))
            })
        {
            missing.push(format!("framework binary outside app: {label}"));
            continue;
        }
        let info = inspect_macho_file_for_cputype(bin_path, main_cputype, false)?;
        let expected = ExpectedImage {
            cputype: main_cputype,
            platform: platform.as_deref(),
        };
        missing.extend(image_mismatches(label, &info, expected));
        let own_usable_rpath = has_frameworks_rpath(&info.rpaths, is_main);
        if is_main {
            platform.clone_from(&info.platform);
            sdk_version.clone_from(&info.sdk_version);
            main_cputype = Some(info.cputype);
            main_has_frameworks_rpath = own_usable_rpath;
        }
        // In dyld, embedded frameworks inherit the main executable's `@executable_path/Frameworks`
        // (or `@loader_path/Frameworks`) LC_RPATH at process load time. Prebuilt React Native
        // and Expo frameworks rely on that host rpath and only carry CI build rpaths themselves.
        let has_usable_rpath = own_usable_rpath || (!is_main && main_has_frameworks_rpath);
        for dylib in &info.required_dylibs {
            if let Some(rel) = dylib.strip_prefix("@rpath/")
                && !rel.starts_with("libswift")
            {
                if !rpath_target_contained(&frameworks_dir, canonical_fws.as_deref(), rel) {
                    missing.push(format!("{dylib} (needed by {label})"));
                } else if !has_usable_rpath {
                    missing.push(format!(
                        "missing LC_RPATH (@executable_path/Frameworks or @loader_path) in {label} for {dylib}"
                    ));
                }
            }
        }
    }

    let mut binaries_checked = binaries.len();
    let expected = ExpectedImage {
        cputype: main_cputype,
        platform: platform.as_deref(),
    };
    for extension in app_extension_bundles(app_bundle_dir)? {
        let (checked, problems) = audit_app_extension(app_bundle_dir, &extension, expected)?;
        binaries_checked = binaries_checked.saturating_add(checked);
        missing.extend(problems);
    }

    Ok(RpathAuditReport {
        platform,
        sdk_version,
        binaries_checked,
        missing_libraries: missing,
    })
}

/// Properties of the app executable that every other image in the bundle must share.
#[derive(Clone, Copy)]
struct ExpectedImage<'a> {
    cputype: Option<u32>,
    platform: Option<&'a str>,
}

/// Audits one `.appex` and returns the number of binaries inspected with the problems found.
fn audit_app_extension(
    app_bundle_dir: &Path,
    extension: &AppExtensionBundle,
    expected: ExpectedImage<'_>,
) -> Result<(usize, Vec<String>), XdevError> {
    let label = extension.label();
    let executable = extension.executable_path();
    if executable.is_symlink() || !executable.is_file() {
        return Ok((0, vec![format!("missing executable in {label}")]));
    }
    let mut binaries = vec![(extension.executable.clone(), executable)];
    let frameworks_dir = extension.path.join("Frameworks");
    if frameworks_dir.is_dir() {
        binaries.extend(collect_framework_binaries(&frameworks_dir)?);
    }

    let canonical_app =
        fs::canonicalize(app_bundle_dir).map_err(|err| XdevError::io(app_bundle_dir, &err))?;
    let mut problems = Vec::new();
    let mut host_rpaths = Vec::new();
    for (idx, (relative, path)) in binaries.iter().enumerate() {
        let name = format!("{label}/{relative}");
        if !fs::canonicalize(path).is_ok_and(|real| real.starts_with(&canonical_app)) {
            problems.push(format!("binary outside app: {name}"));
            continue;
        }
        let info = inspect_macho_file_for_cputype(path, expected.cputype, false)?;
        problems.extend(image_mismatches(&name, &info, expected));
        if idx == 0 && info.text_bytes == 0 {
            problems.push(format!(
                "empty or missing __text section in {name}: the linker stripped the extension's code"
            ));
        }
        // As for the app, frameworks also search the rpaths of the executable that loads them.
        let loader_dir = path.parent().unwrap_or(&extension.path);
        let search = RpathSearch {
            canonical_app: &canonical_app,
            executable_dir: &extension.path,
            loader_dir,
        };
        let mut dirs = host_rpaths.clone();
        dirs.extend(info.rpaths.iter().filter_map(|rpath| search.resolve(rpath)));
        problems.extend(search.unresolved(&name, &info.required_dylibs, &dirs));
        if idx == 0 {
            host_rpaths = dirs;
        }
    }
    Ok((binaries.len(), problems))
}

fn image_mismatches(
    label: &str,
    info: &MachOInspection,
    expected: ExpectedImage<'_>,
) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(cputype) = expected.cputype
        && info.cputype != cputype
    {
        problems.push(format!(
            "architecture mismatch in {label}: expected {}, got {}",
            cputype_label(cputype),
            cputype_label(info.cputype)
        ));
    }
    if let (Some(platform), Some(actual)) = (expected.platform, info.platform.as_deref())
        && actual != platform
    {
        problems.push(format!(
            "platform mismatch in {label}: expected {platform}, got {actual}"
        ));
    }
    problems
}

/// Resolves `LC_RPATH` entries of one image to directories inside the app bundle.
struct RpathSearch<'a> {
    canonical_app: &'a Path,
    executable_dir: &'a Path,
    loader_dir: &'a Path,
}

impl RpathSearch<'_> {
    /// Maps `@executable_path/...` or `@loader_path/...` to a directory. Other search paths name
    /// the build machine or the OS and cannot supply an embedded framework.
    fn resolve(&self, rpath: &str) -> Option<PathBuf> {
        let (base, rest) = rpath
            .strip_prefix("@executable_path")
            .map(|rest| (self.executable_dir, rest))
            .or_else(|| {
                rpath
                    .strip_prefix("@loader_path")
                    .map(|rest| (self.loader_dir, rest))
            })?;
        let rest = rest.trim_matches('/');
        Some(if rest.is_empty() {
            base.to_path_buf()
        } else {
            base.join(rest)
        })
    }

    fn unresolved(&self, label: &str, dylibs: &[String], dirs: &[PathBuf]) -> Vec<String> {
        dylibs
            .iter()
            .filter_map(|dylib| Some((dylib, dylib.strip_prefix("@rpath/")?)))
            .filter(|(_, relative)| !relative.starts_with("libswift"))
            .filter(|(_, relative)| {
                !dirs.iter().any(|dir| {
                    let candidate = dir.join(relative);
                    candidate.is_file()
                        && fs::canonicalize(&candidate)
                            .is_ok_and(|real| real.starts_with(self.canonical_app))
                })
            })
            .map(|(dylib, _)| format!("{dylib} (needed by {label})"))
            .collect()
    }
}

type BundleBinaries = (Vec<(String, PathBuf)>, Option<PathBuf>);

/// Lists the app executable, every binary embedded in `<app_bundle>/Frameworks/`, and the
/// executable of every App Extension, each with its path relative to the bundle. The app executable
/// is always first.
///
/// # Errors
///
/// Returns [`XdevError`] when `executable_name` is not a plain filename, is missing, or the
/// frameworks or extensions cannot be read.
pub fn app_binaries(
    app_bundle_dir: &Path,
    executable_name: &str,
) -> Result<Vec<(String, PathBuf)>, XdevError> {
    let (mut binaries, _) = bundle_binaries(app_bundle_dir, executable_name)?;
    for extension in app_extension_bundles(app_bundle_dir)? {
        let path = extension.executable_path();
        if path.is_file() {
            let label = format!("{}/{}", extension.label(), extension.executable);
            binaries.push((label, path));
        }
    }
    Ok(binaries)
}

fn bundle_binaries(
    app_bundle_dir: &Path,
    executable_name: &str,
) -> Result<BundleBinaries, XdevError> {
    let main_bin = app_bundle_dir.join(executable_name);
    if Path::new(executable_name).file_name() != Some(executable_name.as_ref())
        || main_bin.is_symlink()
        || app_bundle_dir.join("Frameworks").is_symlink()
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "unsafe application binary path",
        ));
    }
    if !main_bin.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("app executable missing: {}", main_bin.display()),
        ));
    }

    let mut binaries = vec![(executable_name.to_owned(), main_bin)];
    let frameworks_dir = app_bundle_dir.join("Frameworks");
    let canonical_fws = if frameworks_dir.is_dir() {
        binaries.extend(collect_framework_binaries(&frameworks_dir)?);
        fs::canonicalize(&frameworks_dir).ok()
    } else {
        None
    };

    Ok((binaries, canonical_fws))
}

fn collect_framework_binaries(frameworks_dir: &Path) -> Result<Vec<(String, PathBuf)>, XdevError> {
    let entries =
        fs::read_dir(frameworks_dir).map_err(|err| XdevError::io(frameworks_dir, &err))?;
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(frameworks_dir, &err))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".framework") {
            let fw_bin = entry.path().join(stem);
            if fw_bin.is_file() {
                out.push((format!("Frameworks/{name}/{stem}"), fw_bin));
            }
        } else if entry
            .path()
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dylib"))
            && entry.path().is_file()
        {
            out.push((format!("Frameworks/{name}"), entry.path()));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn rpath_target_contained(frameworks_dir: &Path, canonical_fws: Option<&Path>, rel: &str) -> bool {
    let candidate = frameworks_dir.join(rel);
    if !candidate.is_file() {
        return false;
    }
    let Some(root) = canonical_fws else {
        return false;
    };
    fs::canonicalize(&candidate).is_ok_and(|real| real.starts_with(root))
}

fn has_frameworks_rpath(rpaths: &[String], is_main: bool) -> bool {
    rpaths.iter().any(|rpath| {
        let trimmed = rpath.trim_end_matches('/');
        trimmed == "@executable_path/Frameworks"
            || (is_main && trimmed == "@loader_path/Frameworks")
            || (!is_main && trimmed == "@loader_path/..")
    })
}

/// Extracts every `NSClassFromString(@"<Class>")` entry from `RCTThirdPartyComponentsProvider.mm`
/// and verifies each corresponding `_OBJC_CLASS_$_<Class>` symbol is defined in `binary_path`.
///
/// # Errors
///
/// Returns [`XdevError`] if `binary_path` cannot be inspected as a valid Mach-O binary.
pub fn verify_fabric_components(
    binary_path: &Path,
    provider_mm_source: &str,
) -> Result<FabricAuditReport, XdevError> {
    let classes = extract_registered_fabric_classes(provider_mm_source);
    let info = inspect_macho_file(binary_path, true)?;
    let mut missing_classes = Vec::new();
    for class_name in &classes {
        let symbol = format!("_OBJC_CLASS_$_{class_name}");
        if !info.defined_external_symbols.contains(&symbol) {
            missing_classes.push(class_name.clone());
        }
    }
    Ok(FabricAuditReport {
        classes_checked: classes.len(),
        missing_classes,
    })
}

/// Verifies every undefined `14ExpoModulesJSI` symbol referenced by prebuilt `ExpoModulesCore`
/// is defined and exported by `ExpoModulesJSI`.
///
/// # Errors
///
/// Returns [`XdevError`] if either Mach-O binary cannot be inspected.
pub fn verify_expo_jsi_abi(
    expo_core_binary: &Path,
    expo_jsi_binary: &Path,
) -> Result<ExpoJsiAbiReport, XdevError> {
    let jsi_info = inspect_macho_file(expo_jsi_binary, true)?;
    let core_info = inspect_macho_file_for_cputype(expo_core_binary, Some(jsi_info.cputype), true)?;

    let imports: Vec<&String> = core_info
        .undefined_symbols
        .iter()
        .filter(|sym| sym.contains("14ExpoModulesJSI"))
        .collect();
    let mut missing_symbols = Vec::new();
    for sym in &imports {
        if !jsi_info.defined_external_symbols.contains(*sym) {
            missing_symbols.push((*sym).clone());
        }
    }
    Ok(ExpoJsiAbiReport {
        imports_checked: imports.len(),
        exports_found: jsi_info.defined_external_symbols.len(),
        missing_symbols,
    })
}

/// Extracts unique class names from `NSClassFromString(@"...")` calls in Objective-C++ source.
#[must_use]
pub fn extract_registered_fabric_classes(source: &str) -> Vec<String> {
    const NEEDLE: &str = "NSClassFromString(@\"";
    let mut classes = Vec::new();
    let mut seen = BTreeSet::new();
    let mut rest = source;

    while let Some(pos) = rest.find(NEEDLE) {
        let Some(after) = rest.get(pos + NEEDLE.len()..) else {
            break;
        };
        let Some(end) = after.find('"') else {
            break;
        };
        if let Some(name) = after.get(..end)
            && !name.is_empty()
            && seen.insert(name.to_owned())
        {
            classes.push(name.to_owned());
        }
        rest = after.get(end + 1..).unwrap_or("");
    }
    classes
}

/// Returns `true` when `path` is a static `ar` archive (either a direct `!<arch>\n` archive or
/// a universal/fat binary whose architecture slices are `ar` archives rather than `Mach-O` images).
///
/// # Errors
///
/// Returns [`XdevError`] if `path` cannot be opened or read.
pub fn is_static_archive_binary(path: &Path) -> Result<bool, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let file_len = file
        .metadata()
        .map_err(|err| XdevError::io(path, &err))?
        .len();
    if file_len < 8 {
        return Ok(false);
    }
    let mut head = [0u8; 8];
    file.read_exact(&mut head)
        .map_err(|err| XdevError::io(path, &err))?;
    if &head == AR_ARCHIVE_MAGIC {
        return Ok(true);
    }
    let le_magic = read_le_u32(&head, 0)?;
    let be_magic = read_be_u32(&head, 0)?;
    if be_magic != FAT_MAGIC_BE && le_magic != FAT_CIGAM_LE {
        return Ok(false);
    }
    let arch_count = usize::try_from(read_be_u32(&head, 4)?).unwrap_or(0);
    if arch_count == 0
        || arch_count > FAT_ARCHS_MAX
        || file_len < 8u64.saturating_add(u64::try_from(arch_count).unwrap_or(0).saturating_mul(20))
    {
        return Ok(false);
    }
    let mut offsets = Vec::with_capacity(arch_count);
    for _ in 0..arch_count {
        let mut entry = [0u8; 20];
        file.read_exact(&mut entry)
            .map_err(|err| XdevError::io(path, &err))?;
        let offset = u64::from(read_be_u32(&entry, 8)?);
        if offset.saturating_add(8) <= file_len {
            offsets.push(offset);
        }
    }
    if offsets.is_empty() {
        return Ok(false);
    }
    for offset in offsets {
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| XdevError::io(path, &err))?;
        let mut slice_head = [0u8; 8];
        file.read_exact(&mut slice_head)
            .map_err(|err| XdevError::io(path, &err))?;
        if &slice_head != AR_ARCHIVE_MAGIC {
            return Ok(false);
        }
    }
    Ok(true)
}

fn locate_slice_offset(
    file: &mut File,
    file_len: u64,
    preferred_cputype: Option<u32>,
    path: &Path,
) -> Result<u64, XdevError> {
    let mut magic_buf = [0u8; 4];
    file.read_exact(&mut magic_buf)
        .map_err(|err| XdevError::io(path, &err))?;
    let little_endian_magic = u32::from_le_bytes(magic_buf);
    if little_endian_magic == MH_MAGIC_64 {
        return Ok(0);
    }

    let big_endian_magic = u32::from_be_bytes(magic_buf);
    if big_endian_magic != FAT_MAGIC_BE && little_endian_magic != FAT_CIGAM_LE {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "unsupported or non-Mach-O binary header in {}",
                path.display()
            ),
        ));
    }

    let mut count_buf = [0u8; 4];
    file.read_exact(&mut count_buf)
        .map_err(|err| XdevError::io(path, &err))?;
    let arch_count = usize::try_from(u32::from_be_bytes(count_buf)).unwrap_or(0);
    if arch_count == 0 || arch_count > FAT_ARCHS_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "invalid universal Mach-O slice count ({arch_count}) in {}",
                path.display()
            ),
        ));
    }

    let target_cpu = preferred_cputype.unwrap_or(CPU_TYPE_ARM64);
    let mut fallback: Option<u64> = None;
    for _ in 0..arch_count {
        let mut entry = [0u8; 20];
        file.read_exact(&mut entry)
            .map_err(|err| XdevError::io(path, &err))?;
        let cpu = read_be_u32(&entry, 0)?;
        let offset = u64::from(read_be_u32(&entry, 8)?);
        if offset >= file_len {
            continue;
        }
        if cpu == target_cpu {
            return Ok(offset);
        }
        if fallback.is_none() {
            fallback = Some(offset);
        }
    }

    if let Some(req_cpu) = preferred_cputype {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "universal Mach-O {} lacks required {} slice",
                path.display(),
                cputype_label(req_cpu),
            ),
        ));
    }

    fallback.ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "no usable slice found in universal Mach-O {}",
                path.display()
            ),
        )
    })
}

fn cputype_label(cputype: u32) -> &'static str {
    match cputype {
        CPU_TYPE_ARM64 => "arm64",
        CPU_TYPE_X86_64 => "x86_64",
        _ => "unknown",
    }
}

/// Reads the header and load commands of one slice, and where its `LC_SYMTAB` tables are.
fn parse_macho_slice(
    file: &mut File,
    slice_offset: u64,
    path: &Path,
) -> Result<(MachOInspection, Option<SymtabLocation>), XdevError> {
    file.seek(SeekFrom::Start(slice_offset))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut header = [0u8; 32];
    file.read_exact(&mut header)
        .map_err(|err| XdevError::io(path, &err))?;
    if read_le_u32(&header, 0)? != MH_MAGIC_64 {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "Mach-O slice is not 64-bit little-endian: {}",
                path.display()
            ),
        ));
    }

    let ncmds = usize::try_from(read_le_u32(&header, 16)?).unwrap_or(0);
    let sizeofcmds = usize::try_from(read_le_u32(&header, 20)?).unwrap_or(0);
    if sizeofcmds > LOAD_COMMANDS_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("Mach-O load commands exceed {LOAD_COMMANDS_BYTES_MAX} bytes"),
        ));
    }

    let mut cmds_buf = vec![0u8; sizeofcmds];
    file.read_exact(&mut cmds_buf)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut inspection = MachOInspection {
        cputype: read_le_u32(&header, 4)?,
        ..MachOInspection::default()
    };
    let mut symtab_cmd = None;
    parse_load_commands(&cmds_buf, ncmds, &mut inspection, &mut symtab_cmd)?;

    Ok((inspection, symtab_cmd))
}

fn parse_load_commands(
    cmds_buf: &[u8],
    ncmds: usize,
    inspection: &mut MachOInspection,
    symtab_cmd: &mut Option<SymtabLocation>,
) -> Result<(), XdevError> {
    let mut cursor: usize = 0;
    for _ in 0..ncmds {
        if cursor.saturating_add(8) > cmds_buf.len() {
            break;
        }
        let cmd = read_le_u32(cmds_buf, cursor)?;
        let cmdsize = usize::try_from(read_le_u32(cmds_buf, cursor + 4)?).unwrap_or(0);
        if cmdsize < 8 || cursor.saturating_add(cmdsize) > cmds_buf.len() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "truncated or malformed Mach-O load command",
            ));
        }
        let cmd_slice = cmds_buf.get(cursor..cursor + cmdsize).unwrap_or(&[]);
        match cmd {
            LC_LOAD_DYLIB | LC_REEXPORT_DYLIB => {
                if let Some(name) = read_lc_string(cmd_slice, 8) {
                    inspection.required_dylibs.push(name);
                }
            }
            LC_LOAD_WEAK_DYLIB => {
                if let Some(name) = read_lc_string(cmd_slice, 8) {
                    inspection.weak_dylibs.push(name);
                }
            }
            LC_RPATH => {
                if let Some(rpath) = read_lc_string(cmd_slice, 8) {
                    inspection.rpaths.push(rpath);
                }
            }
            LC_CODE_SIGNATURE if cmd_slice.len() >= 16 => {
                if read_le_u32(cmd_slice, 12)? > 0 {
                    inspection.has_code_signature = true;
                }
            }
            LC_UUID => inspection.uuid = cmd_slice.get(8..24).map(hex_upper),
            LC_SEGMENT_64 => {
                inspection.has_debug_info |= section_bytes(cmd_slice, b"__debug_info\0") > 0;
                inspection.text_bytes = inspection
                    .text_bytes
                    .saturating_add(section_bytes(cmd_slice, b"__text\0"));
                inspection.has_entitlements_section |=
                    section_bytes(cmd_slice, b"__entitlements\0") > 0;
            }
            LC_BUILD_VERSION if cmd_slice.len() >= 12 => {
                parse_build_version_command(cmd_slice, inspection)?;
            }
            LC_SYMTAB if cmd_slice.len() >= 24 => {
                *symtab_cmd = Some((
                    read_le_u32(cmd_slice, 8)?,
                    read_le_u32(cmd_slice, 12)?,
                    read_le_u32(cmd_slice, 16)?,
                    read_le_u32(cmd_slice, 20)?,
                ));
            }
            _ => {}
        }
        cursor = cursor.saturating_add(cmdsize);
    }
    Ok(())
}

fn hex_upper(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    bytes
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .filter_map(|digit| DIGITS.get(usize::from(digit)))
        .map(|digit| char::from(*digit))
        .collect()
}

/// Returns the size of the section an `LC_SEGMENT_64` command lists under the NUL-terminated
/// `name`, or zero when it lists none.
fn section_bytes(cmd_slice: &[u8], name: &[u8]) -> u64 {
    const SEGMENT_HEADER_BYTES: usize = 72;
    const SECTION_BYTES: usize = 80;
    let sections = cmd_slice.get(SEGMENT_HEADER_BYTES..).unwrap_or_default();
    sections
        .as_chunks::<SECTION_BYTES>()
        .0
        .iter()
        .filter(|section| section.starts_with(name))
        .filter_map(|section| section.get(40..48)?.try_into().ok())
        .map(u64::from_le_bytes)
        .fold(0, u64::saturating_add)
}

fn format_macho_packed_version(word: u32) -> String {
    let major = word >> 16;
    let minor = (word >> 8) & 0xff;
    let patch = word & 0xff;
    if patch == 0 {
        format!("{major}.{minor}")
    } else {
        format!("{major}.{minor}.{patch}")
    }
}

fn parse_build_version_command(
    cmd_slice: &[u8],
    inspection: &mut MachOInspection,
) -> Result<(), XdevError> {
    let plat = read_le_u32(cmd_slice, 8)?;
    inspection.platform = Some(match plat {
        2 => "ios_device".to_owned(),
        7 => "ios_simulator".to_owned(),
        1 => "macos".to_owned(),
        other => format!("platform_{other}"),
    });
    if cmd_slice.len() >= 20 {
        let sdk_word = read_le_u32(cmd_slice, 16)?;
        if sdk_word > 0 {
            inspection.sdk_version = Some(format_macho_packed_version(sdk_word));
        }
    }
    Ok(())
}

/// One defined or undefined symbol from `LC_SYMTAB`; debugging entries are never reported.
struct Symbol<'a> {
    name: Cow<'a, str>,
    external: bool,
    defined: bool,
}

fn read_symtab(
    file: &mut File,
    slice_offset: u64,
    file_len: u64,
    location: SymtabLocation,
    path: &Path,
    mut visit: impl FnMut(Symbol<'_>),
) -> Result<(), XdevError> {
    read_nlists(
        file,
        slice_offset,
        file_len,
        location,
        path,
        |n_type, name| {
            if (n_type & N_STAB) == 0 && !name.is_empty() {
                visit(Symbol {
                    name,
                    external: (n_type & N_EXT) != 0,
                    defined: (n_type & N_TYPE) != N_UNDF,
                });
            }
        },
    )
}

/// Passes the type and name of every `LC_SYMTAB` entry to `visit`, debugging entries included.
fn read_nlists(
    file: &mut File,
    slice_offset: u64,
    file_len: u64,
    location: SymtabLocation,
    path: &Path,
    mut visit: impl FnMut(u8, Cow<'_, str>),
) -> Result<(), XdevError> {
    let (symoff, nsyms_u32, stroff, strsize_u32) = location;
    let nsyms = usize::try_from(nsyms_u32).unwrap_or(0);
    let strsize = usize::try_from(strsize_u32).unwrap_or(0);
    if nsyms > SYMBOLS_COUNT_MAX || strsize > STR_TABLE_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "Mach-O symbol table exceeds safety bounds in {}",
                path.display()
            ),
        ));
    }

    let sym_bytes_len = nsyms.saturating_mul(16);
    let sym_start = slice_offset.saturating_add(u64::from(symoff));
    let str_start = slice_offset.saturating_add(u64::from(stroff));
    if sym_start.saturating_add(u64::try_from(sym_bytes_len).unwrap_or(u64::MAX)) > file_len
        || str_start.saturating_add(u64::from(strsize_u32)) > file_len
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("Mach-O LC_SYMTAB extends past EOF in {}", path.display()),
        ));
    }

    let mut str_buf = vec![0u8; strsize];
    file.seek(SeekFrom::Start(str_start))
        .map_err(|err| XdevError::io(path, &err))?;
    file.read_exact(&mut str_buf)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut sym_buf = vec![0u8; sym_bytes_len];
    file.seek(SeekFrom::Start(sym_start))
        .map_err(|err| XdevError::io(path, &err))?;
    file.read_exact(&mut sym_buf)
        .map_err(|err| XdevError::io(path, &err))?;

    for idx in 0..nsyms {
        let off = idx.saturating_mul(16);
        let n_strx = usize::try_from(read_le_u32(&sym_buf, off)?).unwrap_or(usize::MAX);
        let n_type = sym_buf.get(off + 4).copied().unwrap_or(0);
        visit(n_type, c_string(&str_buf, n_strx).unwrap_or_default());
    }

    Ok(())
}

fn read_lc_string(cmd_slice: &[u8], offset_field_pos: usize) -> Option<String> {
    let str_off = usize::try_from(read_le_u32(cmd_slice, offset_field_pos).ok()?).ok()?;
    read_c_string(cmd_slice, str_off)
}

fn read_c_string(buf: &[u8], start: usize) -> Option<String> {
    c_string(buf, start).map(Cow::into_owned)
}

fn c_string(buf: &[u8], start: usize) -> Option<Cow<'_, str>> {
    let tail = buf.get(start..)?;
    let nul_pos = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    Some(String::from_utf8_lossy(tail.get(..nul_pos)?))
}

fn read_le_u32(buf: &[u8], offset: usize) -> Result<u32, XdevError> {
    let bytes: [u8; 4] = buf
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "unexpected EOF reading Mach-O u32",
            )
        })?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_be_u32(buf: &[u8], offset: usize) -> Result<u32, XdevError> {
    let bytes: [u8; 4] = buf
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| {
            XdevError::new(ErrorCode::InvalidManifest, "unexpected EOF reading fat u32")
        })?;
    Ok(u32::from_be_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    /// Synthesizes a minimal valid 64-bit little-endian Mach-O binary with dylibs & symbols.
    fn build_synthetic_macho(dylibs: &[&str], defined: &[&str], undefined: &[&str]) -> Vec<u8> {
        build_synthetic_macho_with_opts(
            dylibs,
            defined,
            undefined,
            Some(2),
            Some("@executable_path/Frameworks"),
        )
    }

    fn build_synthetic_macho_with_opts(
        dylibs: &[&str],
        defined: &[&str],
        undefined: &[&str],
        platform: Option<u32>,
        rpath: Option<&str>,
    ) -> Vec<u8> {
        let (load_cmds, load_count) = encode_test_load_commands(dylibs, platform, rpath);
        let symtab_cmd_size: u32 = 24;
        let sizeofcmds = u32::try_from(load_cmds.len()).unwrap() + symtab_cmd_size;
        let symoff = 32 + sizeofcmds;
        let (nlists, strtab, nsyms) = encode_test_symtab(defined, undefined);
        let stroff = symoff + u32::try_from(nlists.len()).unwrap();
        let strsize = u32::try_from(strtab.len()).unwrap();

        let mut symtab_cmd = Vec::new();
        symtab_cmd.extend_from_slice(&LC_SYMTAB.to_le_bytes());
        symtab_cmd.extend_from_slice(&symtab_cmd_size.to_le_bytes());
        symtab_cmd.extend_from_slice(&symoff.to_le_bytes());
        symtab_cmd.extend_from_slice(&nsyms.to_le_bytes());
        symtab_cmd.extend_from_slice(&stroff.to_le_bytes());
        symtab_cmd.extend_from_slice(&strsize.to_le_bytes());

        let ncmds = u32::try_from(load_count + 1).unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
        out.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        out.extend_from_slice(&ncmds.to_le_bytes());
        out.extend_from_slice(&sizeofcmds.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&load_cmds);
        out.extend_from_slice(&symtab_cmd);
        out.extend_from_slice(&nlists);
        out.extend_from_slice(&strtab);
        out
    }

    fn encode_test_load_commands(
        dylibs: &[&str],
        platform: Option<u32>,
        rpath: Option<&str>,
    ) -> (Vec<u8>, usize) {
        let mut load_cmds = Vec::new();
        let mut count = dylibs.len();
        for dylib in dylibs {
            let mut cmd = Vec::new();
            cmd.extend_from_slice(&LC_LOAD_DYLIB.to_le_bytes());
            let mut str_bytes = dylib.as_bytes().to_vec();
            str_bytes.push(0);
            while (24 + str_bytes.len()) % 8 != 0 {
                str_bytes.push(0);
            }
            let cmdsize = u32::try_from(24 + str_bytes.len()).unwrap();
            cmd.extend_from_slice(&cmdsize.to_le_bytes());
            cmd.extend_from_slice(&24u32.to_le_bytes());
            cmd.extend_from_slice(&[0u8; 12]);
            cmd.extend_from_slice(&str_bytes);
            load_cmds.extend_from_slice(&cmd);
        }
        if let Some(rp) = rpath {
            count += 1;
            let mut cmd = Vec::new();
            cmd.extend_from_slice(&LC_RPATH.to_le_bytes());
            let mut str_bytes = rp.as_bytes().to_vec();
            str_bytes.push(0);
            while (12 + str_bytes.len()) % 8 != 0 {
                str_bytes.push(0);
            }
            let cmdsize = u32::try_from(12 + str_bytes.len()).unwrap();
            cmd.extend_from_slice(&cmdsize.to_le_bytes());
            cmd.extend_from_slice(&12u32.to_le_bytes());
            cmd.extend_from_slice(&str_bytes);
            load_cmds.extend_from_slice(&cmd);
        }
        if let Some(plat) = platform {
            count += 1;
            load_cmds.extend_from_slice(&LC_BUILD_VERSION.to_le_bytes());
            load_cmds.extend_from_slice(&24u32.to_le_bytes());
            load_cmds.extend_from_slice(&plat.to_le_bytes());
            load_cmds.extend_from_slice(&[0u8; 12]);
        }
        (load_cmds, count)
    }

    fn encode_test_symtab(defined: &[&str], undefined: &[&str]) -> (Vec<u8>, Vec<u8>, u32) {
        let mut strtab = vec![0u8];
        let mut nlists = Vec::new();
        for sym in defined {
            let off = u32::try_from(strtab.len()).unwrap();
            strtab.extend_from_slice(sym.as_bytes());
            strtab.push(0);
            nlists.extend_from_slice(&off.to_le_bytes());
            nlists.push(0x0f); // N_EXT | N_SECT
            nlists.push(1);
            nlists.extend_from_slice(&0u16.to_le_bytes());
            nlists.extend_from_slice(&0u64.to_le_bytes());
        }
        for sym in undefined {
            let off = u32::try_from(strtab.len()).unwrap();
            strtab.extend_from_slice(sym.as_bytes());
            strtab.push(0);
            nlists.extend_from_slice(&off.to_le_bytes());
            nlists.push(0x01); // N_EXT | N_UNDF
            nlists.push(0);
            nlists.extend_from_slice(&0u16.to_le_bytes());
            nlists.extend_from_slice(&0u64.to_le_bytes());
        }
        let nsyms = u32::try_from(defined.len() + undefined.len()).unwrap();
        (nlists, strtab, nsyms)
    }

    #[test]
    fn lists_debug_object_files_once_and_refuses_universal_binaries() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("App");
        let names = [
            "/b/libKit.a(one.o)",
            "/b/libKit.a(two.o)",
            "/b/main.o",
            "/b/Kit.swiftmodule",
            "_main",
        ];
        let mut bytes = build_synthetic_macho(&[], &names, &[]);
        fs::write(&path, &bytes).unwrap();
        let mut file = File::open(&path).unwrap();
        let (_, location) = parse_macho_slice(&mut file, 0, &path).unwrap();
        let table = usize::try_from(location.unwrap().0).unwrap();
        for (entry, n_type) in [N_OSO, N_OSO, N_OSO, N_AST].into_iter().enumerate() {
            bytes[table + entry * 16 + 4] = n_type;
        }
        fs::write(&path, &bytes).unwrap();
        let expected = ["/b/libKit.a", "/b/main.o", "/b/Kit.swiftmodule"].map(PathBuf::from);
        assert_eq!(debug_object_files(&path).unwrap(), expected.into());
        let symbols = inspect_macho_file(&path, true).unwrap();
        assert_eq!(
            symbols.defined_external_symbols,
            ["_main".to_owned()].into()
        );

        fs::write(&path, [FAT_MAGIC_BE.to_be_bytes(), [0; 4]].concat()).unwrap();
        assert!(debug_object_files(&path).is_err());
    }

    #[test]
    fn lists_swift_types_the_binary_defines() {
        const N_SECT: u8 = 0x0e;
        const N_GSYM: u8 = 0x20;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("Widget");
        let defined = [
            "_$s6Widget6ConfigVMn",
            "_$s6Widget6Secret33_0123456789ABCDEF0123456789ABCDEFLLVMn",
            "_$s6Widget5StaleVMn",
            "_$s6Widget6ConfigVMa",
            "_main",
        ];
        let mut bytes = build_synthetic_macho(&[], &defined, &["_$s10AppIntents6WidgetVMn"]);
        let config = "6Widget6ConfigV".to_owned();
        let secret = "6Widget6Secret33_0123456789ABCDEF0123456789ABCDEFLLV".to_owned();
        let stale = "6Widget5StaleV".to_owned();
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            defined_swift_types(&path, CPU_TYPE_ARM64).unwrap(),
            BTreeSet::from([config.clone(), secret.clone(), stale])
        );

        // A private type has a local symbol, and a debugging entry defines nothing.
        let load_commands = usize::try_from(read_le_u32(&bytes, 20).unwrap()).unwrap();
        let symbol_type = |index: usize| 32 + load_commands + 16 * index + 4;
        bytes[symbol_type(1)] = N_SECT;
        bytes[symbol_type(2)] = N_GSYM;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            defined_swift_types(&path, CPU_TYPE_ARM64).unwrap(),
            BTreeSet::from([config, secret])
        );
        let external = inspect_macho_file(&path, true).unwrap();
        assert_eq!(external.defined_external_symbols.len(), 3);

        bytes.truncate(bytes.len() - 1);
        fs::write(&path, &bytes).unwrap();
        assert!(defined_swift_types(&path, CPU_TYPE_ARM64).is_err());
        fs::write(&path, b"#!/bin/sh").unwrap();
        assert!(defined_swift_types(&path, CPU_TYPE_ARM64).is_err());
    }

    #[test]
    fn catches_missing_embedded_rpath_framework_and_passes_when_present() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Harbour.app");
        let fws = app.join("Frameworks");
        fs::create_dir_all(&fws).unwrap();

        let app_bytes = build_synthetic_macho(
            &[
                "@rpath/ExpoImage.framework/ExpoImage",
                "/usr/lib/libSystem.B.dylib",
            ],
            &["_OBJC_CLASS_$_RNSScreen", "_main"],
            &[],
        );
        fs::write(app.join("Harbour"), app_bytes).unwrap();

        let expo_image_dir = fws.join("ExpoImage.framework");
        fs::create_dir_all(&expo_image_dir).unwrap();
        let expo_image_bytes =
            build_synthetic_macho(&["@rpath/SDWebImage.framework/SDWebImage"], &[], &[]);
        fs::write(expo_image_dir.join("ExpoImage"), expo_image_bytes).unwrap();

        let report_missing = verify_app_rpath_dependencies(&app, "Harbour").unwrap();
        assert_eq!(report_missing.binaries_checked, 2);
        assert_eq!(report_missing.missing_libraries.len(), 1);
        assert!(report_missing.missing_libraries[0].contains("SDWebImage.framework"));

        let sd_dir = fws.join("SDWebImage.framework");
        fs::create_dir_all(&sd_dir).unwrap();
        fs::write(
            sd_dir.join("SDWebImage"),
            build_synthetic_macho(&[], &[], &[]),
        )
        .unwrap();

        let report_ok = verify_app_rpath_dependencies(&app, "Harbour").unwrap();
        assert_eq!(report_ok.platform.as_deref(), Some("ios_device"));
        assert_eq!(report_ok.binaries_checked, 3);
        assert_eq!(report_ok.missing_libraries, Vec::<String>::new());

        // Simulator binary without LC_RPATH reports ios_simulator and catches missing LC_RPATH
        let sim_app = dir.path().join("SimApp.app");
        let sim_fws = sim_app.join("Frameworks/Foo.framework");
        fs::create_dir_all(&sim_fws).unwrap();
        fs::write(
            sim_fws.join("Foo"),
            build_synthetic_macho_with_opts(&[], &[], &[], Some(7), None),
        )
        .unwrap();
        fs::write(
            sim_app.join("SimApp"),
            build_synthetic_macho_with_opts(&["@rpath/Foo.framework/Foo"], &[], &[], Some(7), None),
        )
        .unwrap();
        let sim_report = verify_app_rpath_dependencies(&sim_app, "SimApp").unwrap();
        assert_eq!(sim_report.platform.as_deref(), Some("ios_simulator"));
        assert_eq!(sim_report.missing_libraries.len(), 1);
        assert!(sim_report.missing_libraries[0].contains("missing LC_RPATH"));
    }

    #[test]
    fn inherits_host_frameworks_rpath_and_rejects_bare_loader_path() {
        let dir = TempDir::new().unwrap();

        // Prebuilt embedded frameworks often have empty or CI-only LC_RPATH and inherit
        // `@executable_path/Frameworks` from the main app executable at runtime.
        let inherited_app = dir.path().join("InheritedApp.app");
        let inherited_fws = inherited_app.join("Frameworks");
        fs::create_dir_all(inherited_fws.join("Parent.framework")).unwrap();
        fs::create_dir_all(inherited_fws.join("Child.framework")).unwrap();
        fs::write(
            inherited_app.join("InheritedApp"),
            build_synthetic_macho(&["@rpath/Parent.framework/Parent"], &[], &[]),
        )
        .unwrap();
        fs::write(
            inherited_fws.join("Parent.framework/Parent"),
            build_synthetic_macho_with_opts(
                &["@rpath/Child.framework/Child"],
                &[],
                &[],
                Some(2),
                Some("/Users/ci/DerivedData/PackageFrameworks"),
            ),
        )
        .unwrap();
        fs::write(
            inherited_fws.join("Child.framework/Child"),
            build_synthetic_macho_with_opts(&[], &[], &[], Some(2), None),
        )
        .unwrap();
        let inherited_report =
            verify_app_rpath_dependencies(&inherited_app, "InheritedApp").unwrap();
        assert_eq!(inherited_report.missing_libraries, Vec::<String>::new());
    }

    #[test]
    fn rejects_bare_loader_path_and_accepts_parent_loader_path() {
        let dir = TempDir::new().unwrap();

        // Without host `@executable_path/Frameworks`, an embedded framework lacking `@loader_path/..`
        // fails, and bare `@loader_path` on the main executable does not resolve `Frameworks/`.
        let broken_app = dir.path().join("BrokenApp.app");
        let broken_fws = broken_app.join("Frameworks");
        fs::create_dir_all(broken_fws.join("Parent.framework")).unwrap();
        fs::create_dir_all(broken_fws.join("Child.framework")).unwrap();
        fs::write(
            broken_app.join("BrokenApp"),
            build_synthetic_macho_with_opts(
                &["@rpath/Parent.framework/Parent"],
                &[],
                &[],
                Some(2),
                Some("@loader_path"),
            ),
        )
        .unwrap();
        fs::write(
            broken_fws.join("Parent.framework/Parent"),
            build_synthetic_macho_with_opts(
                &["@rpath/Child.framework/Child"],
                &[],
                &[],
                Some(2),
                None,
            ),
        )
        .unwrap();
        fs::write(
            broken_fws.join("Child.framework/Child"),
            build_synthetic_macho_with_opts(&[], &[], &[], Some(2), None),
        )
        .unwrap();
        let broken_report = verify_app_rpath_dependencies(&broken_app, "BrokenApp").unwrap();
        assert_eq!(broken_report.missing_libraries.len(), 2);
        assert!(
            broken_report
                .missing_libraries
                .iter()
                .all(|msg| msg.contains("missing LC_RPATH"))
        );

        // Framework with `@loader_path/..` passes even when main binary lacks Frameworks rpath.
        fs::write(
            broken_app.join("BrokenApp"),
            build_synthetic_macho_with_opts(&[], &[], &[], Some(2), None),
        )
        .unwrap();
        fs::write(
            broken_fws.join("Parent.framework/Parent"),
            build_synthetic_macho_with_opts(
                &["@rpath/Child.framework/Child"],
                &[],
                &[],
                Some(2),
                Some("@loader_path/.."),
            ),
        )
        .unwrap();
        let loader_parent_report = verify_app_rpath_dependencies(&broken_app, "BrokenApp").unwrap();
        assert_eq!(loader_parent_report.missing_libraries, Vec::<String>::new());
    }

    #[test]
    fn audits_loose_dylibs_rejects_platform_mismatch_and_out_of_bundle_symlinks() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("App.app");
        let fws = app.join("Frameworks");
        fs::create_dir_all(&fws).unwrap();
        fs::write(
            app.join("App"),
            build_synthetic_macho(&["@rpath/libextra.dylib"], &[], &[]),
        )
        .unwrap();

        // Loose dylib missing its own dependency fails.
        fs::write(
            fws.join("libextra.dylib"),
            build_synthetic_macho(&["@rpath/Missing.framework/Missing"], &[], &[]),
        )
        .unwrap();
        let missing_dep = verify_app_rpath_dependencies(&app, "App").unwrap();
        assert_eq!(missing_dep.binaries_checked, 2);
        assert!(missing_dep.missing_libraries[0].contains("Missing.framework"));

        // Platform mismatch (ios_simulator framework inside ios_device app) fails.
        fs::create_dir_all(fws.join("Missing.framework")).unwrap();
        fs::write(
            fws.join("Missing.framework/Missing"),
            build_synthetic_macho_with_opts(&[], &[], &[], Some(7), None),
        )
        .unwrap();
        let mismatch = verify_app_rpath_dependencies(&app, "App").unwrap();
        assert!(
            mismatch
                .missing_libraries
                .iter()
                .any(|m| m.contains("platform mismatch"))
        );

        // Matching platform passes; directory or out-of-bundle symlink at @rpath target fails.
        fs::write(
            fws.join("Missing.framework/Missing"),
            build_synthetic_macho_with_opts(&[], &[], &[], Some(2), None),
        )
        .unwrap();
        assert_eq!(
            verify_app_rpath_dependencies(&app, "App")
                .unwrap()
                .missing_libraries,
            Vec::<String>::new()
        );

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.dylib");
            fs::write(&outside, build_synthetic_macho(&[], &[], &[])).unwrap();
            fs::remove_file(fws.join("libextra.dylib")).unwrap();
            std::os::unix::fs::symlink(&outside, fws.join("libextra.dylib")).unwrap();
            let sym_res = verify_app_rpath_dependencies(&app, "App").unwrap();
            assert_ne!(sym_res.missing_libraries, Vec::<String>::new());
        }
    }

    #[test]
    fn verifies_fabric_component_symbols_and_expo_jsi_abi() {
        let dir = TempDir::new().unwrap();
        let app_bin = dir.path().join("App");
        fs::write(
            &app_bin,
            build_synthetic_macho(
                &[],
                &["_OBJC_CLASS_$_RNSVGPath", "_OBJC_CLASS_$_RNSScreen"],
                &[],
            ),
        )
        .unwrap();

        let provider = r#"
          @"RNSVGPath": NSClassFromString(@"RNSVGPath"),
          @"MissingView": NSClassFromString(@"MissingView"),
        "#;
        let fabric = verify_fabric_components(&app_bin, provider).unwrap();
        assert_eq!(fabric.classes_checked, 2);
        assert_eq!(fabric.missing_classes, vec!["MissingView"]);

        let core_bin = dir.path().join("ExpoModulesCore");
        let jsi_bin = dir.path().join("ExpoModulesJSI");
        fs::write(
            &core_bin,
            build_synthetic_macho(&[], &[], &["_$s14ExpoModulesJSI9JavaScriptV"]),
        )
        .unwrap();
        fs::write(
            &jsi_bin,
            build_synthetic_macho(&[], &["_$s14ExpoModulesJSI9JavaScriptV"], &[]),
        )
        .unwrap();

        let abi = verify_expo_jsi_abi(&core_bin, &jsi_bin).unwrap();
        assert_eq!(abi.imports_checked, 1);
        assert_eq!(abi.missing_symbols, Vec::<String>::new());
    }

    #[test]
    fn verifies_x86_64_universal_slice_matching_and_rejects_arch_mismatch() {
        let dir = TempDir::new().unwrap();
        let sim_app = dir.path().join("SimX64.app");
        let fws = sim_app.join("Frameworks");
        fs::create_dir_all(fws.join("Univ.framework")).unwrap();

        let mut main_x64 = build_synthetic_macho_with_opts(
            &["@rpath/Univ.framework/Univ"],
            &[],
            &[],
            Some(7),
            Some("@executable_path/Frameworks"),
        );
        main_x64[4..8].copy_from_slice(&CPU_TYPE_X86_64.to_le_bytes());
        fs::write(sim_app.join("SimX64"), &main_x64).unwrap();

        let arm64_slice = build_synthetic_macho_with_opts(&[], &[], &[], Some(7), None);
        let mut x64_slice = build_synthetic_macho_with_opts(&[], &[], &[], Some(7), None);
        x64_slice[4..8].copy_from_slice(&CPU_TYPE_X86_64.to_le_bytes());

        // Assemble universal fat header with [arm64, x86_64] slices.
        let slice1_off = 4096u32;
        let slice2_off = slice1_off + u32::try_from(arm64_slice.len()).unwrap() + 16;
        let mut fat = Vec::new();
        fat.extend_from_slice(&FAT_MAGIC_BE.to_be_bytes());
        fat.extend_from_slice(&2u32.to_be_bytes());
        fat.extend_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
        fat.extend_from_slice(&0u32.to_be_bytes());
        fat.extend_from_slice(&slice1_off.to_be_bytes());
        fat.extend_from_slice(&u32::try_from(arm64_slice.len()).unwrap().to_be_bytes());
        fat.extend_from_slice(&12u32.to_be_bytes());
        fat.extend_from_slice(&CPU_TYPE_X86_64.to_be_bytes());
        fat.extend_from_slice(&3u32.to_be_bytes());
        fat.extend_from_slice(&slice2_off.to_be_bytes());
        fat.extend_from_slice(&u32::try_from(x64_slice.len()).unwrap().to_be_bytes());
        fat.extend_from_slice(&12u32.to_be_bytes());
        fat.resize(slice1_off as usize, 0);
        fat.extend_from_slice(&arm64_slice);
        fat.resize(slice2_off as usize, 0);
        fat.extend_from_slice(&x64_slice);
        fs::write(fws.join("Univ.framework/Univ"), &fat).unwrap();

        let report = verify_app_rpath_dependencies(&sim_app, "SimX64").unwrap();
        assert_eq!(report.platform.as_deref(), Some("ios_simulator"));
        assert_eq!(report.missing_libraries, Vec::<String>::new());

        // Replacing universal framework with thin arm64-only fails architecture check.
        fs::write(fws.join("Univ.framework/Univ"), &arm64_slice).unwrap();
        let mismatch = verify_app_rpath_dependencies(&sim_app, "SimX64").unwrap();
        assert!(
            mismatch
                .missing_libraries
                .iter()
                .any(|m| m.contains("architecture mismatch"))
        );
    }

    #[test]
    fn rejects_non_macho_file() {
        let dir = TempDir::new().unwrap();
        let bogus = dir.path().join("not-a-binary");
        fs::write(&bogus, b"hello world not mach-o").unwrap();
        assert_eq!(
            inspect_macho_file(&bogus, false).unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn parses_lc_build_version_sdk_version() {
        let dir = TempDir::new().unwrap();
        let mut bytes = build_synthetic_macho_with_opts(&[], &[], &[], Some(2), None);
        // Zero sdk slot yields `None`.
        let p_zero = dir.path().join("zero");
        fs::write(&p_zero, &bytes).unwrap();
        assert_eq!(
            inspect_macho_file(&p_zero, false).unwrap().sdk_version,
            None
        );

        // Patch packed sdk field inside the single LC_BUILD_VERSION load command (header=32).
        let sdk_offset = 32 + 16;
        let sdk_27_0: u32 = 27 << 16;
        bytes[sdk_offset..sdk_offset + 4].copy_from_slice(&sdk_27_0.to_le_bytes());
        let p_27 = dir.path().join("sdk27");
        fs::write(&p_27, &bytes).unwrap();
        let info_27 = inspect_macho_file(&p_27, false).unwrap();
        assert_eq!(info_27.platform.as_deref(), Some("ios_device"));
        assert_eq!(info_27.sdk_version.as_deref(), Some("27.0"));

        let sdk_26_2_1: u32 = (26 << 16) | (2 << 8) | 1;
        bytes[sdk_offset..sdk_offset + 4].copy_from_slice(&sdk_26_2_1.to_le_bytes());
        let p_26 = dir.path().join("sdk26");
        fs::write(&p_26, &bytes).unwrap();
        assert_eq!(
            inspect_macho_file(&p_26, false)
                .unwrap()
                .sdk_version
                .as_deref(),
            Some("26.2.1")
        );
    }

    fn build_universal_test_binary(slices: &[(u32, &[u8])]) -> Vec<u8> {
        let header_len = 8usize + slices.len() * 20usize;
        let mut body = Vec::new();
        let mut entries = Vec::new();
        for (cpu, payload) in slices {
            let offset = u32::try_from(header_len + body.len()).unwrap();
            let size = u32::try_from(payload.len()).unwrap();
            entries.extend_from_slice(&cpu.to_be_bytes());
            entries.extend_from_slice(&0u32.to_be_bytes());
            entries.extend_from_slice(&offset.to_be_bytes());
            entries.extend_from_slice(&size.to_be_bytes());
            entries.extend_from_slice(&0u32.to_be_bytes());
            body.extend_from_slice(payload);
        }
        let mut out = Vec::with_capacity(header_len + body.len());
        out.extend_from_slice(&FAT_MAGIC_BE.to_be_bytes());
        out.extend_from_slice(&u32::try_from(slices.len()).unwrap().to_be_bytes());
        out.extend_from_slice(&entries);
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn detects_direct_and_universal_static_archives() {
        let dir = TempDir::new().unwrap();
        let ar_bytes = b"!<arch>\n/               0           0     0     0       4         `\n\x00\x00\x00\x00";
        let direct_ar = dir.path().join("libStatic.a");
        fs::write(&direct_ar, ar_bytes).unwrap();
        assert!(is_static_archive_binary(&direct_ar).unwrap());

        let fat_ar = dir.path().join("Sentry");
        fs::write(
            &fat_ar,
            build_universal_test_binary(&[(CPU_TYPE_ARM64, ar_bytes), (CPU_TYPE_ARM64, ar_bytes)]),
        )
        .unwrap();
        assert!(is_static_archive_binary(&fat_ar).unwrap());

        let macho_bytes = build_synthetic_macho(&[], &[], &[]);
        let thin_macho = dir.path().join("ThinDylib");
        fs::write(&thin_macho, &macho_bytes).unwrap();
        assert!(!is_static_archive_binary(&thin_macho).unwrap());

        let fat_macho = dir.path().join("FatDylib");
        fs::write(
            &fat_macho,
            build_universal_test_binary(&[
                (CPU_TYPE_ARM64, &macho_bytes),
                (CPU_TYPE_X86_64, &macho_bytes),
            ]),
        )
        .unwrap();
        assert!(!is_static_archive_binary(&fat_macho).unwrap());
    }

    #[test]
    fn reads_the_uuid_and_whether_a_binary_has_source_lines() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("Demo");
        let write = |debug_info_bytes: u8| {
            let mut commands = [LC_UUID, 24].map(u32::to_le_bytes).concat();
            commands.extend(0xA0..=0xAFu8);
            let mut segment = [LC_SEGMENT_64, 152].map(u32::to_le_bytes).concat();
            segment.resize(152, 0);
            segment[72..84].copy_from_slice(b"__debug_info");
            segment[72 + 40] = debug_info_bytes;
            commands.extend(segment);
            let size = u32::try_from(commands.len()).unwrap();
            let mut bytes = [MH_MAGIC_64, CPU_TYPE_ARM64, 0, 2, 2, size, 0, 0]
                .map(u32::to_le_bytes)
                .concat();
            bytes.extend(commands);
            fs::write(&path, bytes).unwrap();
            inspect_macho_file(&path, false).unwrap()
        };
        let with_lines = write(1);
        assert_eq!(
            with_lines.uuid.as_deref(),
            Some("A0A1A2A3A4A5A6A7A8A9AAABACADAEAF")
        );
        assert!(with_lines.has_debug_info);
        assert!(!write(0).has_debug_info);

        let plain = build_synthetic_macho(&[], &[], &[]);
        fs::write(&path, plain).unwrap();
        let plain = inspect_macho_file(&path, false).unwrap();
        assert_eq!((plain.uuid, plain.has_debug_info), (None, false));
    }

    /// A Mach-O executable with several rpaths and a `__text` section of `text_bytes`.
    fn extension_macho(
        cputype: u32,
        dylibs: &[&str],
        rpaths: &[&str],
        text_bytes: Option<u64>,
    ) -> Vec<u8> {
        let (mut commands, mut count) = encode_test_load_commands(dylibs, Some(2), None);
        for rpath in rpaths {
            let (command, added) = encode_test_load_commands(&[], None, Some(rpath));
            commands.extend(command);
            count += added;
        }
        if let Some(size) = text_bytes {
            let mut segment = [LC_SEGMENT_64, 152].map(u32::to_le_bytes).concat();
            segment.resize(152, 0);
            segment[8..14].copy_from_slice(b"__TEXT");
            segment[72..78].copy_from_slice(b"__text");
            segment[88..94].copy_from_slice(b"__TEXT");
            segment[112..120].copy_from_slice(&size.to_le_bytes());
            commands.extend(segment);
            count += 1;
        }
        let ncmds = u32::try_from(count).unwrap();
        let size = u32::try_from(commands.len()).unwrap();
        let mut bytes = [MH_MAGIC_64, cputype, 0, 2, ncmds, size, 0, 0]
            .map(u32::to_le_bytes)
            .concat();
        bytes.extend(commands);
        bytes
    }

    const XTOOL_EXTENSION_RPATHS: [&str; 2] = [
        "@executable_path/../../Frameworks",
        "@executable_path/Frameworks",
    ];

    /// An app with an embedded `Shared.framework` and `PlugIns/Widgets.appex/Widgets`.
    fn app_with_extension(root: &Path, extension: &[u8]) -> PathBuf {
        let app = root.join("Demo.app");
        let shared = app.join("Frameworks/Shared.framework");
        let appex = app.join("PlugIns/Widgets.appex");
        fs::create_dir_all(&shared).unwrap();
        fs::create_dir_all(&appex).unwrap();
        fs::write(app.join("Demo"), build_synthetic_macho(&[], &[], &[])).unwrap();
        fs::write(shared.join("Shared"), build_synthetic_macho(&[], &[], &[])).unwrap();
        fs::write(appex.join("Widgets"), extension).unwrap();
        app
    }

    fn audit_problems(app: &Path) -> Vec<String> {
        verify_app_rpath_dependencies(app, "Demo")
            .unwrap()
            .missing_libraries
    }

    #[test]
    fn app_extension_resolves_frameworks_of_the_app_and_its_own() {
        let dir = TempDir::new().unwrap();
        let extension = extension_macho(
            CPU_TYPE_ARM64,
            &[
                "@rpath/Shared.framework/Shared",
                "@rpath/Own.framework/Own",
                "@rpath/libswiftCore.dylib",
            ],
            &XTOOL_EXTENSION_RPATHS,
            Some(64),
        );
        let app = app_with_extension(dir.path(), &extension);
        assert_eq!(
            audit_problems(&app),
            ["@rpath/Own.framework/Own (needed by PlugIns/Widgets.appex/Widgets)"]
        );

        // The extension's framework finds the app's through the extension's rpaths.
        let own = app.join("PlugIns/Widgets.appex/Frameworks/Own.framework");
        fs::create_dir_all(&own).unwrap();
        fs::write(
            own.join("Own"),
            build_synthetic_macho_with_opts(
                &["@rpath/Shared.framework/Shared"],
                &[],
                &[],
                Some(2),
                None,
            ),
        )
        .unwrap();
        let report = verify_app_rpath_dependencies(&app, "Demo").unwrap();
        assert_eq!(report.missing_libraries, Vec::<String>::new());
        assert_eq!(report.binaries_checked, 4);
    }

    #[test]
    fn app_extension_needs_its_own_rpath_to_the_app_frameworks() {
        let dir = TempDir::new().unwrap();
        let extension = extension_macho(
            CPU_TYPE_ARM64,
            &["@rpath/Shared.framework/Shared"],
            &["@executable_path/Frameworks", "/usr/lib/swift"],
            Some(64),
        );
        let problems = audit_problems(&app_with_extension(dir.path(), &extension));
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("Shared.framework"));
    }

    #[test]
    fn rejects_dead_stripped_mismatched_and_missing_app_extension_executables() {
        for text_bytes in [None, Some(0)] {
            let dir = TempDir::new().unwrap();
            let extension =
                extension_macho(CPU_TYPE_ARM64, &[], &XTOOL_EXTENSION_RPATHS, text_bytes);
            let problems = audit_problems(&app_with_extension(dir.path(), &extension));
            assert_eq!(problems.len(), 1);
            assert!(problems[0].contains("__text section in PlugIns/Widgets.appex/Widgets"));
        }

        let dir = TempDir::new().unwrap();
        let intel = extension_macho(CPU_TYPE_X86_64, &[], &[], Some(64));
        let app = app_with_extension(dir.path(), &intel);
        assert!(audit_problems(&app)[0].contains("architecture mismatch"));

        fs::remove_file(app.join("PlugIns/Widgets.appex/Widgets")).unwrap();
        assert_eq!(
            audit_problems(&app),
            ["missing executable in PlugIns/Widgets.appex"]
        );
    }
}
