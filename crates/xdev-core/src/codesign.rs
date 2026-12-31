//! Clean-room pure-Rust Mach-O 64-bit ad-hoc `LC_CODE_SIGNATURE` signer.
//!
//! Ensures simulator `.app` executables and embedded frameworks/dylibs carry valid
//! ad-hoc code signatures (`CS_ADHOC` with embedded XML/DER simulator entitlements for
//! main app executables when `CFBundleIdentifier` is present in `Info.plist`, and
//! `CS_ADHOC | CS_LINKER_SIGNED` for bare binaries/frameworks) matching the target
//! architecture without external tools.

use std::collections::BTreeSet;
use std::fs::{self, DirEntry, File};
use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::app_extension::{AppExtensionBundle, app_extension_bundles};
use crate::bundle_seal::{BundleSeal, seal_bundle};
use crate::error::{ErrorCode, XdevError};
use crate::macho::{CPU_TYPE_ARM64, CPU_TYPE_X86_64, inspect_macho_file_for_cputype};
use crate::plist_util::{INFO_PLIST_BYTES_MAX, encode_xml_plist};

const MH_MAGIC_64: u32 = 0xfeed_facf;
const MH_EXECUTE: u32 = 0x0000_0002;
const FAT_MAGIC_BE: u32 = 0xcafe_babe;
const FAT_ARCHS_MAX: usize = 32;

const LC_SEGMENT_64: u32 = 0x0000_0019;
const LC_CODE_SIGNATURE: u32 = 0x0000_001d;

const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_EMBEDDED_ENTITLEMENTS: u32 = 0xfade_7171;
const CSMAGIC_EMBEDDED_DER_ENTITLEMENTS: u32 = 0xfade_7172;
const CSSLOT_CODEDIRECTORY: u32 = 0;
const CSSLOT_INFO_PLIST: u32 = 1;
const CSSLOT_RESOURCES: u32 = 3;
const CSSLOT_ENTITLEMENTS: u32 = 5;
const CSSLOT_DER_ENTITLEMENTS: u32 = 7;
const CD_VERSION_EXEC_SEG: u32 = 0x0002_0400;
const CS_ADHOC: u32 = 0x0000_0002;
const CS_ADHOC_LINKER_SIGNED: u32 = 0x0002_0002;
const CD_FIXED_HEADER_LEN: usize = 112;
const CD_FIXED_HEADER_LEN_U32: u32 = 112;
const SUPERBLOB_BASE_HEADER_LEN: usize = 12;
const SUPERBLOB_INDEX_LEN: usize = 8;
const SUPERBLOB_COUNT_MAX: usize = 64;
const ENTITLEMENTS_DEPTH_MAX: usize = 16;
const ENTITLEMENT_BLOB_BYTES_MAX: usize = 256 * 1024;
const LOAD_COMMANDS_BYTES_MAX: usize = 8 * 1024 * 1024;
const IDENT_READ_MAX: usize = 4096;
/// Header, identifier and special slots of a code directory.
const CODEDIR_HEAD_MAX: usize = 2 * IDENT_READ_MAX;
const CS_SHA256_LEN: usize = 32;
const CODE_PAGE_SIZE: usize = 4096;
const CODE_PAGE_SHIFT: u8 = 12;
const STRIP_WALK_ENTRIES_MAX: usize = 250_000;
const SIMULATOR_TEAM_PREFIX: &str = "0000000000";

/// Default iOS Simulator entitlements of an app's main executable so `securityd` grants Keychain
/// access (`SecItem` APIs) and debug attach (`get-task-allow`) without `-34018`
/// (`errSecMissingEntitlement`).
///
/// They belong in the program's `__TEXT,__entitlements` section, as Xcode links them. macOS refuses
/// to start an ad-hoc signed app whose signature holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulatorEntitlements {
    /// `application-identifier` value (for example `"0000000000.com.example.app"`).
    pub application_identifier: String,
    /// `keychain-access-groups` list (for example `["0000000000.com.example.app"]`).
    pub keychain_access_groups: Vec<String>,
    /// `get-task-allow` boolean entitlement.
    pub get_task_allow: bool,
}

impl SimulatorEntitlements {
    /// Builds the standard iOS Simulator ad-hoc entitlement set for `bundle_id`.
    #[must_use]
    pub fn for_bundle_id(bundle_id: &str) -> Self {
        let app_id = format!("{SIMULATOR_TEAM_PREFIX}.{bundle_id}");
        Self {
            application_identifier: app_id.clone(),
            keychain_access_groups: vec![app_id],
            get_task_allow: true,
        }
    }

    /// Encodes the entitlements as the XML property list the linker embeds.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when the property list cannot be encoded.
    pub fn to_xml_plist(&self) -> Result<Vec<u8>, XdevError> {
        encode_xml_plist(&plist::Value::Dictionary(self.to_dictionary()))
    }

    fn to_dictionary(&self) -> plist::Dictionary {
        let groups = self.keychain_access_groups.iter().cloned();
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "application-identifier".to_owned(),
            plist::Value::String(self.application_identifier.clone()),
        );
        dict.insert(
            "get-task-allow".to_owned(),
            plist::Value::Boolean(self.get_task_allow),
        );
        dict.insert(
            "keychain-access-groups".to_owned(),
            plist::Value::Array(groups.map(plist::Value::String).collect()),
        );
        dict
    }
}

/// Summary returned by [`adhoc_sign_app_bundle`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct AdhocSignReport {
    /// Total Mach-O binaries inspected (app executable + embedded frameworks/dylibs).
    pub binaries_checked: usize,
    /// Number of binaries newly ad-hoc signed in place inside the `.app` bundle.
    pub binaries_signed: usize,
    /// Number of universal fat frameworks thinned to the target slice before signing.
    pub thinned_binaries: usize,
    /// Number of build-only entries stripped from embedded `.framework` directories.
    pub stripped_entries: usize,
    /// Total bytes saved by stripping framework build artifacts and thinning fat binaries.
    pub bytes_saved: u64,
}

#[derive(Debug, Clone, Copy)]
struct LinkeditLoc {
    cmd_offset: usize,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
}

#[derive(Debug, Clone, Copy)]
struct CodeSigLoc {
    cmd_offset: usize,
    dataoff: usize,
    datasize: usize,
    has_simulator_entitlements: bool,
    ident_matches: bool,
}

#[derive(Debug, Clone, Copy)]
struct ThinLayout {
    filetype: u32,
    ncmds: u32,
    sizeofcmds: u32,
    code_signature: Option<CodeSigLoc>,
    text_range: Option<(u64, u64)>,
    linkedit: Option<LinkeditLoc>,
    min_section_off: usize,
    max_non_linkedit_end: u64,
}

#[derive(Debug, Clone, Copy)]
struct SigPatch {
    cmd_offset: usize,
    is_replacing: bool,
    sig_off_u32: u32,
    sig_size_u32: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct CodeDirBlobs<'a> {
    xml_entitlements: Option<&'a [u8]>,
    der_entitlements: Option<&'a [u8]>,
    /// The digests of the bundle around the program.
    seal: Option<BundleSeal>,
    /// Marks the signature as one a linker made, which any later signer may replace.
    is_linker_signed: bool,
}

impl CodeDirBlobs<'_> {
    /// The bare signature that a linker makes.
    const LINKER: Self = Self {
        xml_entitlements: None,
        der_entitlements: None,
        seal: None,
        is_linker_signed: true,
    };

    fn entitlement_pair(&self) -> Option<(&[u8], &[u8])> {
        self.xml_entitlements.zip(self.der_entitlements)
    }

    /// The number of special slots, which count down from the first code page.
    const fn special_slot_count(&self) -> u32 {
        if self.xml_entitlements.is_some() && self.der_entitlements.is_some() {
            CSSLOT_DER_ENTITLEMENTS
        } else if self.seal.is_some() {
            CSSLOT_RESOURCES
        } else {
            0
        }
    }
}

/// What the ad-hoc signature of a binary has to hold.
#[derive(Debug, Clone, Copy)]
enum SignatureContent<'a> {
    /// Any signature will do, as for frameworks and dylibs.
    Any,
    /// The identifier and the seal of the bundle, and these entitlements unless the program holds
    /// its entitlements in a section.
    Bundle(BundleSeal, Option<&'a SimulatorEntitlements>),
}

/// Ensures every Mach-O executable and embedded framework/dylib in `app_bundle_dir`, including
/// those of its App Extensions (`PlugIns/*.appex`), has an ad-hoc `LC_CODE_SIGNATURE` for `target_cputype` and executable `0o755` permissions on Unix.
///
/// Only mutates files strictly inside `app_bundle_dir`. Strips build-only framework artifacts via
/// [`strip_embedded_framework_dev_files`], thins all universal fat binaries to the single
/// `target_cputype` slice in place, and signs the main executable with the `CFBundleIdentifier` of
/// `Info.plist` (replacing any bare linker signature in place).
///
/// An executable linked with an `__TEXT,__entitlements` section gets a signature without
/// entitlements, the only form that starts on a Mac as well. For any other executable the signature
/// holds [`SimulatorEntitlements`] (XML slot 5 + DER slot 7). Each App Extension executable gets the
/// same for its own identifier. Embedded frameworks and dylibs remain signed without entitlements.
///
/// The app and its extensions also get a list of their files (`_CodeSignature/CodeResources`), which
/// the signature covers. Changing any file afterwards breaks the signature.
///
/// # Errors
///
/// Returns [`XdevError`] when `app_bundle_dir/<executable_name>` is missing, malformed, lacks
/// `target_cputype`, or cannot be signed/written.
pub fn adhoc_sign_app_bundle(
    app_bundle_dir: &Path,
    executable_name: &str,
    target_cputype: u32,
) -> Result<AdhocSignReport, XdevError> {
    let canonical_bundle = canonicalize_bundle(app_bundle_dir)?;
    let (stripped_entries, stripped_bytes) = strip_embedded_framework_dev_files(app_bundle_dir)?;
    let main_bin = app_bundle_dir.join(executable_name);
    if !main_bin.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("app executable missing: {}", main_bin.display()),
        ));
    }

    let bundle_id = read_bundle_identifier(app_bundle_dir, &canonical_bundle)?;
    let mut report = AdhocSignReport {
        stripped_entries,
        bytes_saved: stripped_bytes,
        ..AdhocSignReport::default()
    };
    sign_bundle_frameworks(
        &canonical_bundle,
        app_bundle_dir,
        target_cputype,
        &mut report,
    )?;
    for extension in app_extension_bundles(app_bundle_dir)? {
        sign_app_extension(&canonical_bundle, &extension, target_cputype, &mut report)?;
    }
    // Last, because its signature covers all other files.
    sign_bundle_program(
        &canonical_bundle,
        app_bundle_dir,
        executable_name,
        bundle_id.as_deref(),
        target_cputype,
        &mut report,
    )?;
    Ok(report)
}

fn sign_app_extension(
    canonical_bundle: &Path,
    extension: &AppExtensionBundle,
    target_cputype: u32,
    report: &mut AdhocSignReport,
) -> Result<(), XdevError> {
    let (entries, bytes) = strip_embedded_framework_dev_files(&extension.path)?;
    report.stripped_entries = report.stripped_entries.saturating_add(entries);
    report.bytes_saved = report.bytes_saved.saturating_add(bytes);

    let executable = extension.executable_path();
    if !executable.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("App Extension executable missing: {}", executable.display()),
        ));
    }
    sign_bundle_frameworks(canonical_bundle, &extension.path, target_cputype, report)?;
    sign_bundle_program(
        canonical_bundle,
        &extension.path,
        &extension.executable,
        extension.bundle_id.as_deref(),
        target_cputype,
        report,
    )
}

/// Seals `bundle`, the app or one of its extensions, and signs its executable as `bundle_id`.
fn sign_bundle_program(
    canonical_bundle: &Path,
    bundle: &Path,
    executable_name: &str,
    bundle_id: Option<&str>,
    target_cputype: u32,
    report: &mut AdhocSignReport,
) -> Result<(), XdevError> {
    let path = bundle.join(executable_name);
    assert_inside_bundle(canonical_bundle, &path)?;
    let entitlements = bundle_id.map(SimulatorEntitlements::for_bundle_id);
    let content = if entitlements.is_some() {
        let is_linked = has_entitlements_section(&path, Some(target_cputype))?;
        SignatureContent::Bundle(
            seal_bundle(bundle, executable_name)?,
            entitlements.as_ref().filter(|_| !is_linked),
        )
    } else {
        SignatureContent::Any
    };
    sign_bundle_target(
        canonical_bundle,
        &path,
        bundle_id.unwrap_or(executable_name),
        target_cputype,
        content,
        report,
    )
}

/// Reports whether the linker placed entitlements in the `__TEXT,__entitlements` section of the
/// Mach-O file at `path`.
///
/// # Errors
///
/// Returns [`XdevError`] when `path` cannot be read or is not a 64-bit Mach-O for `target_cputype`.
pub fn has_entitlements_section(
    path: &Path,
    target_cputype: Option<u32>,
) -> Result<bool, XdevError> {
    inspect_macho_file_for_cputype(path, target_cputype, false)
        .map(|inspection| inspection.has_entitlements_section)
}

/// Signs everything in `<owner>/Frameworks/`, where `owner` is the app or one of its extensions.
fn sign_bundle_frameworks(
    canonical_bundle: &Path,
    owner: &Path,
    target_cputype: u32,
    report: &mut AdhocSignReport,
) -> Result<(), XdevError> {
    let frameworks_dir = owner.join("Frameworks");
    if !frameworks_dir.is_dir() {
        return Ok(());
    }
    let mut frameworks = Vec::new();
    collect_bundle_frameworks(&frameworks_dir, &mut frameworks)?;
    for (ident, path) in &frameworks {
        sign_bundle_target(
            canonical_bundle,
            path,
            ident,
            target_cputype,
            SignatureContent::Any,
            report,
        )?;
    }
    Ok(())
}

fn sign_bundle_target(
    canonical_bundle: &Path,
    path: &Path,
    ident: &str,
    target_cputype: u32,
    content: SignatureContent<'_>,
    report: &mut AdhocSignReport,
) -> Result<(), XdevError> {
    assert_inside_bundle(canonical_bundle, path)?;
    let (signed, thinned, saved) =
        ensure_file_adhoc_signed(path, ident, Some(target_cputype), content)?;
    report.binaries_checked = report.binaries_checked.saturating_add(1);
    if signed {
        report.binaries_signed = report.binaries_signed.saturating_add(1);
    }
    if thinned {
        report.thinned_binaries = report.thinned_binaries.saturating_add(1);
    }
    report.bytes_saved = report.bytes_saved.saturating_add(saved);
    Ok(())
}

/// Strips build-only framework artifacts (`Headers`, `PrivateHeaders`, `Modules`, `_CodeSignature`,
/// and `._*` `AppleDouble` files) directly inside `<app_bundle_dir>/Frameworks/*.framework/`.
///
/// Preserves `Info.plist`, framework executables, and runtime resource bundles (`*.bundle`,
/// `Assets.car`, `.nib`, `.lproj`, etc.). Uses `symlink_metadata` so symlinks are never traversed
/// outside `app_bundle_dir`; matched symlinks are unlinked directly without touching their targets.
///
/// # Errors
///
/// Returns [`XdevError`] when `app_bundle_dir` cannot be resolved or filesystem reads/removals fail.
pub fn strip_embedded_framework_dev_files(
    app_bundle_dir: &Path,
) -> Result<(usize, u64), XdevError> {
    let canonical_bundle = canonicalize_bundle(app_bundle_dir)?;
    let frameworks_dir = app_bundle_dir.join("Frameworks");
    let meta = match fs::symlink_metadata(&frameworks_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => return Err(XdevError::io(&frameworks_dir, &err)),
    };
    if !meta.file_type().is_dir() {
        return Ok((0, 0));
    }
    let canonical_fws =
        fs::canonicalize(&frameworks_dir).map_err(|err| XdevError::io(&frameworks_dir, &err))?;
    if !canonical_fws.starts_with(&canonical_bundle) {
        return Ok((0, 0));
    }

    let mut stripped_entries = 0usize;
    let mut bytes_removed = 0u64;
    let entries =
        fs::read_dir(&frameworks_dir).map_err(|err| XdevError::io(&frameworks_dir, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(&frameworks_dir, &err))?;
        let (count, bytes) = strip_single_framework_dir(&canonical_bundle, &entry)?;
        stripped_entries = stripped_entries.saturating_add(count);
        bytes_removed = bytes_removed.saturating_add(bytes);
    }
    Ok((stripped_entries, bytes_removed))
}

/// Ad-hoc signs thin 64-bit Mach-O bytes or thins a universal fat archive to `target_cputype`
/// (signing the extracted slice only when it lacks `LC_CODE_SIGNATURE`).
///
/// Returns `(output_bytes, was_signed, was_thinned)`. Already-signed thin inputs are returned
/// verbatim.
///
/// # Errors
///
/// Returns [`XdevError`] when `identifier` is invalid, `bytes` is not a valid 64-bit Mach-O /
/// fat archive, lacks `target_cputype`, has no `__LINKEDIT` segment, or lacks header command
/// padding.
pub fn adhoc_sign_macho_bytes(
    bytes: &[u8],
    identifier: &str,
    target_cputype: Option<u32>,
) -> Result<(Vec<u8>, bool, bool), XdevError> {
    adhoc_sign_macho_bytes_with_entitlements(bytes, identifier, target_cputype, None)
}

/// Ad-hoc signs thin 64-bit Mach-O bytes or thins a universal fat archive to `target_cputype`,
/// optionally embedding [`SimulatorEntitlements`] (XML slot 5 and DER slot 7) and replacing an
/// existing bare `LC_CODE_SIGNATURE` in place when entitlements or identifier differ.
///
/// Returns `(output_bytes, was_signed, was_thinned)`.
///
/// # Errors
///
/// Returns [`XdevError`] when `identifier` is invalid, `bytes` is not a valid 64-bit Mach-O /
/// fat archive, lacks `target_cputype`, has no `__LINKEDIT` segment, has a non-trailing existing
/// `LC_CODE_SIGNATURE`, or lacks header command padding when adding a new `LC_CODE_SIGNATURE`.
pub fn adhoc_sign_macho_bytes_with_entitlements(
    bytes: &[u8],
    identifier: &str,
    target_cputype: Option<u32>,
    entitlements: Option<&SimulatorEntitlements>,
) -> Result<(Vec<u8>, bool, bool), XdevError> {
    validate_identifier(identifier)?;
    if read_be_u32(bytes, 0).ok() == Some(FAT_MAGIC_BE) {
        let slice = extract_fat_slice(bytes, target_cputype)?;
        let (signed, was_signed) =
            sign_thin_slice(slice, identifier, target_cputype, entitlements)?;
        return Ok((signed, was_signed, true));
    }

    let (signed, was_signed) = sign_thin_slice(bytes, identifier, target_cputype, entitlements)?;
    Ok((signed, was_signed, false))
}

/// Ad-hoc signs the thin Mach-O executable at `path` as `identifier` with the entitlements of the
/// property list `entitlements`, replacing any signature it has.
///
/// `xtool install` reads the entitlements back from the executable when it provisions the app.
///
/// # Errors
///
/// Returns [`XdevError`] when `entitlements` is not a property list dictionary that signatures can
/// represent, or `path` is not a thin 64-bit Mach-O that can be signed and rewritten.
pub fn embed_entitlements(
    path: &Path,
    identifier: &str,
    entitlements: &[u8],
) -> Result<(), XdevError> {
    validate_identifier(identifier)?;
    let invalid = |detail: String| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid entitlements for {identifier}: {detail}"),
        )
    };
    let entitlements = plist::Value::from_reader(Cursor::new(entitlements))
        .map_err(|err| invalid(err.to_string()))?
        .into_dictionary()
        .ok_or_else(|| invalid("not a dictionary".to_owned()))?;
    let blobs = build_entitlement_blobs(&entitlements)?;
    let bytes = fs::read(path).map_err(|err| XdevError::io(path, &err))?;
    let layout = scan_thin_macho(&bytes, identifier, None)?;
    let blobs = CodeDirBlobs {
        xml_entitlements: Some(&blobs.xml),
        der_entitlements: Some(&blobs.der),
        seal: None,
        is_linker_signed: false,
    };
    let signed = write_adhoc_signature(&bytes, &layout, identifier, blobs)?;
    write_atomic_executable(path, &signed)
}

/// Signs `rewritten`, a processed copy of the ad-hoc signed `original` (for example one without
/// debug symbols), with the identifier, entitlements and bundle seal that `original` was signed with.
///
/// Tools such as `llvm-objcopy` replace an existing signature by a bare one, which would lose the
/// entitlements an installer reads back from the binary.
///
/// # Errors
///
/// Returns [`XdevError`] when `original` has no ad-hoc signature (a certificate's signature cannot
/// be recreated) or `rewritten` is not a thin 64-bit Mach-O that can be signed.
pub fn restore_adhoc_signature(original: &[u8], rewritten: &[u8]) -> Result<Vec<u8>, XdevError> {
    let signature = read_adhoc_signature(original).ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            "the binary has no ad-hoc signature to restore",
        )
    })?;
    let layout = scan_thin_macho(rewritten, signature.identifier, None)?;
    write_adhoc_signature(rewritten, &layout, signature.identifier, signature.blobs)
}

/// Reports whether thin Mach-O `bytes` carry an ad-hoc signature that
/// [`restore_adhoc_signature`] can recreate.
#[must_use]
pub fn has_restorable_adhoc_signature(bytes: &[u8]) -> bool {
    read_adhoc_signature(bytes).is_some()
}

struct AdhocSignature<'a> {
    identifier: &'a str,
    blobs: CodeDirBlobs<'a>,
}

fn read_adhoc_signature(bytes: &[u8]) -> Option<AdhocSignature<'_>> {
    const CSSLOT_CMS_SIGNATURE: u32 = 0x0001_0000;
    const BLOB_HEADER_BYTES: usize = 8;

    let layout = scan_thin_macho(bytes, "", None).ok()?;
    let location = layout.code_signature?;
    let end = location.dataoff.checked_add(location.datasize)?;
    let superblob = bytes.get(location.dataoff..end)?;
    if read_be_u32(superblob, 0).ok()? != CSMAGIC_EMBEDDED_SIGNATURE {
        return None;
    }
    let blob = |slot| superblob_slot(superblob, slot);
    if blob(CSSLOT_CMS_SIGNATURE).is_some_and(|cms| cms.len() > BLOB_HEADER_BYTES) {
        return None;
    }
    let directory = blob(CSSLOT_CODEDIRECTORY)?;
    let flags = read_be_u32(directory, 12).ok()?;
    if flags & CS_ADHOC == 0 {
        return None;
    }
    let ident_offset = usize::try_from(read_be_u32(directory, 20).ok()?).ok()?;
    let ident_tail = directory.get(ident_offset..)?;
    let ident_len = ident_tail.iter().position(|byte| *byte == 0)?;
    let identifier = std::str::from_utf8(ident_tail.get(..ident_len)?).ok()?;
    validate_identifier(identifier).ok()?;
    let blobs = CodeDirBlobs {
        xml_entitlements: blob(CSSLOT_ENTITLEMENTS),
        der_entitlements: blob(CSSLOT_DER_ENTITLEMENTS),
        seal: read_seal(directory),
        is_linker_signed: flags & CS_ADHOC_LINKER_SIGNED == CS_ADHOC_LINKER_SIGNED,
    };
    // The writer hashes both entitlement forms or neither.
    (blobs.xml_entitlements.is_some() == blobs.der_entitlements.is_some())
        .then_some(AdhocSignature { identifier, blobs })
}

/// The digests of `Info.plist` and the resource list in a code directory, if it has both.
fn read_seal(directory: &[u8]) -> Option<BundleSeal> {
    let first_page = usize::try_from(read_be_u32(directory, 16).ok()?).ok()?;
    let count = read_be_u32(directory, 24).ok()?;
    if count < CSSLOT_RESOURCES || directory.get(36) != Some(&32) {
        return None;
    }
    let digest = |slot: u32| -> Option<[u8; CS_SHA256_LEN]> {
        let start = first_page.checked_sub(usize::try_from(slot).ok()? * CS_SHA256_LEN)?;
        let digest = directory.get(start..start.checked_add(CS_SHA256_LEN)?)?;
        digest.try_into().ok().filter(|digest| *digest != [0; 32])
    };
    Some(BundleSeal {
        info_plist: digest(CSSLOT_INFO_PLIST)?,
        resources: digest(CSSLOT_RESOURCES)?,
    })
}

fn superblob_slot(superblob: &[u8], wanted: u32) -> Option<&[u8]> {
    let count = usize::try_from(read_be_u32(superblob, 8).ok()?).ok()?;
    let offset = (0..count.min(SUPERBLOB_COUNT_MAX))
        .map(|idx| SUPERBLOB_BASE_HEADER_LEN + idx * SUPERBLOB_INDEX_LEN)
        .find(|entry| read_be_u32(superblob, *entry).ok() == Some(wanted))
        .and_then(|entry| read_be_u32(superblob, entry + 4).ok())?;
    let blob = superblob.get(usize::try_from(offset).ok()?..)?;
    blob.get(..usize::try_from(read_be_u32(blob, 4).ok()?).ok()?)
}

fn validate_identifier(identifier: &str) -> Result<(), XdevError> {
    if identifier.is_empty() || identifier.contains('\0') {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "codesign identifier must be non-empty and contain no NUL bytes",
        ));
    }
    Ok(())
}

fn sign_thin_slice(
    bytes: &[u8],
    identifier: &str,
    target_cputype: Option<u32>,
    entitlements: Option<&SimulatorEntitlements>,
) -> Result<(Vec<u8>, bool), XdevError> {
    let layout = scan_thin_macho(bytes, identifier, target_cputype)?;
    let already_ok = layout.code_signature.is_some_and(|sig| {
        entitlements.is_none() || (sig.has_simulator_entitlements && sig.ident_matches)
    });
    if already_ok {
        return Ok((bytes.to_vec(), false));
    }
    let blobs = build_optional_entitlement_blobs(entitlements)?;
    let blobs = blobs
        .as_ref()
        .map_or(CodeDirBlobs::LINKER, |EntitlementBlobs { xml, der }| {
            CodeDirBlobs {
                xml_entitlements: Some(xml),
                der_entitlements: Some(der),
                seal: None,
                is_linker_signed: false,
            }
        });
    let signed = write_adhoc_signature(bytes, &layout, identifier, blobs)?;
    Ok((signed, true))
}

fn canonicalize_bundle(app_bundle_dir: &Path) -> Result<PathBuf, XdevError> {
    fs::canonicalize(app_bundle_dir).map_err(|err| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "cannot resolve app bundle {}: {err}",
                app_bundle_dir.display()
            ),
        )
    })
}

fn strip_single_framework_dir(
    canonical_bundle: &Path,
    entry: &DirEntry,
) -> Result<(usize, u64), XdevError> {
    let name = entry.file_name();
    if !name.to_string_lossy().ends_with(".framework") {
        return Ok((0, 0));
    }
    let fw_path = entry.path();
    let ft = entry
        .file_type()
        .map_err(|err| XdevError::io(&fw_path, &err))?;
    if !ft.is_dir() {
        return Ok((0, 0));
    }
    let canonical_fw = fs::canonicalize(&fw_path).map_err(|err| XdevError::io(&fw_path, &err))?;
    if !canonical_fw.starts_with(canonical_bundle) {
        return Ok((0, 0));
    }

    let mut stripped = 0usize;
    let mut bytes = 0u64;
    let children = fs::read_dir(&fw_path).map_err(|err| XdevError::io(&fw_path, &err))?;
    for child in children {
        let child = child.map_err(|err| XdevError::io(&fw_path, &err))?;
        let (count, size) = maybe_strip_framework_entry(&child)?;
        stripped = stripped.saturating_add(count);
        bytes = bytes.saturating_add(size);
    }
    Ok((stripped, bytes))
}

fn maybe_strip_framework_entry(entry: &DirEntry) -> Result<(usize, u64), XdevError> {
    let name = entry.file_name();
    if !is_dev_artifact_name(&name.to_string_lossy()) {
        return Ok((0, 0));
    }
    let path = entry.path();
    let meta = fs::symlink_metadata(&path).map_err(|err| XdevError::io(&path, &err))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        fs::remove_file(&path).map_err(|err| XdevError::io(&path, &err))?;
        return Ok((1, 0));
    }
    if ft.is_file() {
        let len = meta.len();
        fs::remove_file(&path).map_err(|err| XdevError::io(&path, &err))?;
        return Ok((1, len));
    }
    if ft.is_dir() {
        let bytes = sum_dir_regular_bytes(&path)?;
        fs::remove_dir_all(&path).map_err(|err| XdevError::io(&path, &err))?;
        return Ok((1, bytes));
    }
    Ok((0, 0))
}

fn is_dev_artifact_name(name: &str) -> bool {
    matches!(
        name,
        "Headers" | "PrivateHeaders" | "Modules" | "_CodeSignature"
    ) || name.starts_with("._")
}

fn sum_dir_regular_bytes(root: &Path) -> Result<u64, XdevError> {
    let mut stack = vec![root.to_path_buf()];
    let mut total = 0u64;
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        for entry in entries {
            visited = visited.saturating_add(1);
            if visited > STRIP_WALK_ENTRIES_MAX {
                return Err(XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    format!(
                        "framework directory exceeds {STRIP_WALK_ENTRIES_MAX} entries: {}",
                        root.display()
                    ),
                ));
            }
            let entry = entry.map_err(|err| XdevError::io(&dir, &err))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|err| XdevError::io(&path, &err))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                total = total.saturating_add(meta.len());
            } else if ft.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(total)
}

fn collect_bundle_frameworks(
    frameworks_dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), XdevError> {
    let entries =
        fs::read_dir(frameworks_dir).map_err(|err| XdevError::io(frameworks_dir, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(frameworks_dir, &err))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".framework") {
            let fw_bin = entry.path().join(stem);
            if fw_bin.is_file() {
                out.push((stem.to_owned(), fw_bin));
            }
        } else if entry
            .path()
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dylib"))
            && entry.path().is_file()
        {
            out.push((name, entry.path()));
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(())
}

fn assert_inside_bundle(canonical_bundle: &Path, target: &Path) -> Result<(), XdevError> {
    let canonical_target = fs::canonicalize(target).map_err(|err| XdevError::io(target, &err))?;
    if !canonical_target.starts_with(canonical_bundle) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "refusing to codesign path outside app bundle: {}",
                target.display()
            ),
        ));
    }
    Ok(())
}

fn read_bundle_identifier(
    app_bundle_dir: &Path,
    canonical_bundle: &Path,
) -> Result<Option<String>, XdevError> {
    let plist_path = app_bundle_dir.join("Info.plist");
    let meta = match fs::symlink_metadata(&plist_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(XdevError::io(&plist_path, &err)),
    };
    assert_inside_bundle(canonical_bundle, &plist_path)?;
    let file_meta = if meta.file_type().is_symlink() {
        fs::metadata(&plist_path).map_err(|err| XdevError::io(&plist_path, &err))?
    } else {
        meta
    };
    if !file_meta.is_file() {
        return Ok(None);
    }
    let max_bytes = u64::try_from(INFO_PLIST_BYTES_MAX).unwrap_or(u64::MAX);
    if file_meta.len() > max_bytes {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("Info.plist exceeds {INFO_PLIST_BYTES_MAX} bytes"),
        ));
    }
    let raw = fs::read(&plist_path).map_err(|err| XdevError::io(&plist_path, &err))?;
    let value = plist::Value::from_reader(Cursor::new(&raw)).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed parsing {}: {err}", plist_path.display()),
        )
    })?;
    let bundle_id = value
        .as_dictionary()
        .and_then(|dict| dict.get("CFBundleIdentifier"))
        .and_then(plist::Value::as_string)
        .map(str::trim)
        .filter(|id| !id.is_empty() && !id.contains('\0'))
        .map(str::to_owned);
    Ok(bundle_id)
}

fn ensure_file_adhoc_signed(
    path: &Path,
    identifier: &str,
    target_cputype: Option<u32>,
    content: SignatureContent<'_>,
) -> Result<(bool, bool, u64), XdevError> {
    let already_ok = match content {
        SignatureContent::Any => is_already_signed_thin_macho(path, target_cputype)?,
        SignatureContent::Bundle(seal, entitlements) => {
            let has_entitlements = entitlements.is_some();
            is_already_signed_as(
                path,
                identifier,
                target_cputype,
                has_entitlements,
                Some(seal),
            )?
        }
    };
    if already_ok {
        ensure_executable_mode(path)?;
        return Ok((false, false, 0));
    }
    let raw = fs::read(path).map_err(|err| XdevError::io(path, &err))?;
    let (mut updated, mut signed, thinned) =
        adhoc_sign_macho_bytes(&raw, identifier, target_cputype)?;
    if let SignatureContent::Bundle(seal, entitlements) = content {
        let entitlements = build_optional_entitlement_blobs(entitlements)?;
        let blobs = CodeDirBlobs {
            xml_entitlements: entitlements.as_ref().map(|blobs| blobs.xml.as_slice()),
            der_entitlements: entitlements.as_ref().map(|blobs| blobs.der.as_slice()),
            seal: Some(seal),
            is_linker_signed: false,
        };
        let layout = scan_thin_macho(&updated, identifier, target_cputype)?;
        updated = write_adhoc_signature(&updated, &layout, identifier, blobs)?;
        signed = true;
    }
    if signed || thinned {
        write_atomic_executable(path, &updated)?;
    } else {
        ensure_executable_mode(path)?;
    }
    let bytes_saved = if thinned {
        u64::try_from(raw.len().saturating_sub(updated.len())).unwrap_or(0)
    } else {
        0
    };
    Ok((signed, thinned, bytes_saved))
}

/// Checks only the 64-bit Mach-O header and load commands so already-signed thin frameworks can
/// skip reading multi-hundred-megabyte payloads into memory.
fn is_already_signed_thin_macho(
    path: &Path,
    target_cputype: Option<u32>,
) -> Result<bool, XdevError> {
    let mut magic = [0u8; 4];
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    match file.read_exact(&mut magic) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => return Ok(false),
        Err(err) => return Err(XdevError::io(path, &err)),
    }
    if u32::from_le_bytes(magic) != MH_MAGIC_64 {
        return Ok(false);
    }
    let info = inspect_macho_file_for_cputype(path, target_cputype, false)?;
    Ok(info.has_code_signature && target_cputype.is_none_or(|req| info.cputype == req))
}

/// Reads `com.apple.security.application-groups` from the embedded XML entitlements slot of a
/// thin 64-bit little-endian Mach-O executable using bounded seeks.
///
/// Returns an empty vector when the file is not a thin 64-bit Mach-O, lacks an `LC_CODE_SIGNATURE`
/// XML entitlements blob, or declares no App Groups.
///
/// # Errors
///
/// Returns [`XdevError`] when `path` cannot be opened or read.
pub fn read_app_group_entitlements(path: &Path) -> Result<Vec<String>, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let Some((dataoff, xml_rel)) = read_xml_entitlements_offset(&mut file, path)? else {
        return Ok(Vec::new());
    };
    let Some(xml_off) = dataoff.checked_add(u64::from(xml_rel)) else {
        return Ok(Vec::new());
    };
    let Some(xml_bytes) = read_xml_entitlements_blob(&mut file, path, xml_off)? else {
        return Ok(Vec::new());
    };
    Ok(parse_app_group_entitlements_xml(&xml_bytes))
}

fn read_xml_entitlements_offset(
    file: &mut File,
    path: &Path,
) -> Result<Option<(u64, u32)>, XdevError> {
    let mut header = [0u8; 32];
    if !read_exact_or_eof(file, path, &mut header)? {
        return Ok(None);
    }
    if read_le_u32(&header, 0).ok() != Some(MH_MAGIC_64) {
        return Ok(None);
    }
    let ncmds = read_le_u32(&header, 16)?;
    let sizeofcmds = usize::try_from(read_le_u32(&header, 20)?).unwrap_or(usize::MAX);
    if sizeofcmds > LOAD_COMMANDS_BYTES_MAX {
        return Ok(None);
    }
    let mut cmds_buf = vec![0u8; sizeofcmds];
    if !read_exact_or_eof(file, path, &mut cmds_buf)? {
        return Ok(None);
    }
    let Some(dataoff) = find_codesig_dataoff(&cmds_buf, ncmds) else {
        return Ok(None);
    };
    file.seek(SeekFrom::Start(dataoff))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut sb_hdr = [0u8; SUPERBLOB_BASE_HEADER_LEN];
    if !read_exact_or_eof(file, path, &mut sb_hdr)? {
        return Ok(None);
    }
    if read_be_u32(&sb_hdr, 0).ok() != Some(CSMAGIC_EMBEDDED_SIGNATURE) {
        return Ok(None);
    }
    let count = usize::try_from(read_be_u32(&sb_hdr, 8).unwrap_or(0)).unwrap_or(0);
    if count == 0 || count > SUPERBLOB_COUNT_MAX {
        return Ok(None);
    }
    let mut index = vec![0u8; count.saturating_mul(SUPERBLOB_INDEX_LEN)];
    if !read_exact_or_eof(file, path, &mut index)? {
        return Ok(None);
    }
    let (_, xml_off, _) = parse_superblob_offsets(&index, count);
    Ok(xml_off.map(|rel| (dataoff, rel)))
}

fn read_xml_entitlements_blob(
    file: &mut File,
    path: &Path,
    xml_off: u64,
) -> Result<Option<Vec<u8>>, XdevError> {
    file.seek(SeekFrom::Start(xml_off))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut blob_hdr = [0u8; 8];
    if !read_exact_or_eof(file, path, &mut blob_hdr)? {
        return Ok(None);
    }
    if read_be_u32(&blob_hdr, 0).ok() != Some(CSMAGIC_EMBEDDED_ENTITLEMENTS) {
        return Ok(None);
    }
    let Ok(length) = usize::try_from(read_be_u32(&blob_hdr, 4).unwrap_or(0)) else {
        return Ok(None);
    };
    if !(8..=ENTITLEMENT_BLOB_BYTES_MAX).contains(&length) {
        return Ok(None);
    }
    let payload_len = length.saturating_sub(8);
    let mut xml_bytes = vec![0u8; payload_len];
    if !read_exact_or_eof(file, path, &mut xml_bytes)? {
        return Ok(None);
    }
    Ok(Some(xml_bytes))
}

/// Returns the App Groups of an XML entitlements property list, without duplicates.
#[must_use]
pub fn parse_app_group_entitlements_xml(xml_bytes: &[u8]) -> Vec<String> {
    let Ok(plist::Value::Dictionary(dict)) = plist::Value::from_reader_xml(Cursor::new(xml_bytes))
    else {
        return Vec::new();
    };
    let Some(plist::Value::Array(groups)) = dict.get("com.apple.security.application-groups")
    else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in groups {
        if let plist::Value::String(id) = entry
            && !id.is_empty()
            && seen.insert(id.clone())
        {
            out.push(id.clone());
        }
    }
    out
}

/// Bounded seek-based check for whether an existing thin Mach-O already has a `CodeDirectory`
/// (`SuperBlob` slot `0`) for `identifier`, either both forms of entitlements (slots `5` and `7`)
/// or none, and the digests of `seal` if one is given.
fn is_already_signed_as(
    path: &Path,
    identifier: &str,
    target_cputype: Option<u32>,
    with_entitlements: bool,
    seal: Option<BundleSeal>,
) -> Result<bool, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let mut header = [0u8; 32];
    if !read_exact_or_eof(&mut file, path, &mut header)? {
        return Ok(false);
    }
    if read_le_u32(&header, 0).ok() != Some(MH_MAGIC_64) {
        return Ok(false);
    }
    let cputype = read_le_u32(&header, 4)?;
    if target_cputype.is_some_and(|req| cputype != req) {
        return Ok(false);
    }
    let ncmds = read_le_u32(&header, 16)?;
    let sizeofcmds = usize::try_from(read_le_u32(&header, 20)?).unwrap_or(usize::MAX);
    if sizeofcmds > LOAD_COMMANDS_BYTES_MAX {
        return Ok(false);
    }
    let mut cmds_buf = vec![0u8; sizeofcmds];
    if !read_exact_or_eof(&mut file, path, &mut cmds_buf)? {
        return Ok(false);
    }
    let Some(dataoff) = find_codesig_dataoff(&cmds_buf, ncmds) else {
        return Ok(false);
    };
    read_entitlement_superblob_slots(
        &mut file,
        path,
        dataoff,
        identifier,
        with_entitlements,
        seal,
    )
}

fn read_exact_or_eof(file: &mut File, path: &Path, buf: &mut [u8]) -> Result<bool, XdevError> {
    match file.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(XdevError::io(path, &err)),
    }
}

fn find_codesig_dataoff(cmds_buf: &[u8], ncmds: u32) -> Option<u64> {
    let mut cursor = 0usize;
    for _ in 0..ncmds {
        let cmd = read_le_u32(cmds_buf, cursor).ok()?;
        let cmdsize =
            usize::try_from(read_le_u32(cmds_buf, cursor.saturating_add(4)).ok()?).ok()?;
        if cmdsize < 8 || cursor.saturating_add(cmdsize) > cmds_buf.len() {
            return None;
        }
        if cmd == LC_CODE_SIGNATURE && cmdsize >= 16 {
            let dataoff = read_le_u32(cmds_buf, cursor.saturating_add(8)).ok()?;
            let datasize = read_le_u32(cmds_buf, cursor.saturating_add(12)).ok()?;
            if datasize > 0 {
                return Some(u64::from(dataoff));
            }
        }
        cursor = cursor.saturating_add(cmdsize);
    }
    None
}

fn read_entitlement_superblob_slots(
    file: &mut File,
    path: &Path,
    dataoff: u64,
    identifier: &str,
    with_entitlements: bool,
    seal: Option<BundleSeal>,
) -> Result<bool, XdevError> {
    file.seek(SeekFrom::Start(dataoff))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut sb_hdr = [0u8; SUPERBLOB_BASE_HEADER_LEN];
    if !read_exact_or_eof(file, path, &mut sb_hdr)? {
        return Ok(false);
    }
    if read_be_u32(&sb_hdr, 0).ok() != Some(CSMAGIC_EMBEDDED_SIGNATURE) {
        return Ok(false);
    }
    let count = usize::try_from(read_be_u32(&sb_hdr, 8).unwrap_or(0)).unwrap_or(0);
    if count == 0 || count > SUPERBLOB_COUNT_MAX {
        return Ok(false);
    }
    let mut index = vec![0u8; count.saturating_mul(SUPERBLOB_INDEX_LEN)];
    if !read_exact_or_eof(file, path, &mut index)? {
        return Ok(false);
    }
    let (cd_off, xml_off, der_off) = parse_superblob_offsets(&index, count);
    let codedir = cd_off.and_then(|cd_rel| dataoff.checked_add(u64::from(cd_rel)));
    if !with_entitlements {
        return Ok(xml_off.is_none()
            && der_off.is_none()
            && check_codedir(file, path, codedir, identifier, seal)?);
    }
    let (Some(xml_rel), Some(der_rel)) = (xml_off, der_off) else {
        return Ok(false);
    };
    if !check_blob_magic(
        file,
        path,
        dataoff.checked_add(u64::from(xml_rel)),
        CSMAGIC_EMBEDDED_ENTITLEMENTS,
    )? {
        return Ok(false);
    }
    if !check_blob_magic(
        file,
        path,
        dataoff.checked_add(u64::from(der_rel)),
        CSMAGIC_EMBEDDED_DER_ENTITLEMENTS,
    )? {
        return Ok(false);
    }
    check_codedir(file, path, codedir, identifier, seal)
}

fn parse_superblob_offsets(index: &[u8], count: usize) -> (Option<u32>, Option<u32>, Option<u32>) {
    let mut cd_off = None;
    let mut xml_off = None;
    let mut der_off = None;
    for idx in 0..count {
        let base = idx.saturating_mul(SUPERBLOB_INDEX_LEN);
        let Ok(slot_type) = read_be_u32(index, base) else {
            break;
        };
        let Ok(slot_off) = read_be_u32(index, base.saturating_add(4)) else {
            break;
        };
        match slot_type {
            CSSLOT_CODEDIRECTORY => cd_off = Some(slot_off),
            CSSLOT_ENTITLEMENTS => xml_off = Some(slot_off),
            CSSLOT_DER_ENTITLEMENTS => der_off = Some(slot_off),
            _ => {}
        }
    }
    (cd_off, xml_off, der_off)
}

fn check_blob_magic(
    file: &mut File,
    path: &Path,
    abs_offset: Option<u64>,
    expected_magic: u32,
) -> Result<bool, XdevError> {
    let Some(off) = abs_offset else {
        return Ok(false);
    };
    file.seek(SeekFrom::Start(off))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut magic_buf = [0u8; 4];
    if !read_exact_or_eof(file, path, &mut magic_buf)? {
        return Ok(false);
    }
    Ok(u32::from_be_bytes(magic_buf) == expected_magic)
}

fn check_codedir(
    file: &mut File,
    path: &Path,
    cd_offset: Option<u64>,
    identifier: &str,
    seal: Option<BundleSeal>,
) -> Result<bool, XdevError> {
    let Some(cd_abs) = cd_offset else {
        return Ok(false);
    };
    if identifier.len() > IDENT_READ_MAX {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(cd_abs))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut cd_hdr = [0u8; 24];
    if !read_exact_or_eof(file, path, &mut cd_hdr)? {
        return Ok(false);
    }
    if read_be_u32(&cd_hdr, 0).ok() != Some(CSMAGIC_CODEDIRECTORY) {
        return Ok(false);
    }
    let Ok(ident_rel) = read_be_u32(&cd_hdr, 20) else {
        return Ok(false);
    };
    let Some(ident_abs) = cd_abs.checked_add(u64::from(ident_rel)) else {
        return Ok(false);
    };
    file.seek(SeekFrom::Start(ident_abs))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut ident_buf = vec![0u8; identifier.len().saturating_add(1)];
    if !read_exact_or_eof(file, path, &mut ident_buf)? {
        return Ok(false);
    }
    if ident_buf.strip_prefix(identifier.as_bytes()) != Some(&[0]) {
        return Ok(false);
    }
    let Some(seal) = seal else {
        return Ok(true);
    };
    // The special slots end where the page hashes begin.
    let first_page = usize::try_from(read_be_u32(&cd_hdr, 16)?).unwrap_or(usize::MAX);
    if first_page > CODEDIR_HEAD_MAX {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(cd_abs))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut head = vec![0u8; first_page];
    Ok(read_exact_or_eof(file, path, &mut head)? && read_seal(&head) == Some(seal))
}

fn write_atomic_executable(path: &Path, bytes: &[u8]) -> Result<(), XdevError> {
    let (stage, mut file) = crate::overlay::StagedFile::create(path)?;
    file.write_all(bytes)
        .map_err(|err| XdevError::io(path, &err))?;
    ensure_executable_mode(stage.path())?;
    file.sync_all().map_err(|err| XdevError::io(path, &err))?;
    stage.publish(path)
}

fn ensure_executable_mode(path: &Path) -> Result<(), XdevError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(path).map_err(|err| XdevError::io(path, &err))?;
        if (meta.permissions().mode() & 0o777) == 0o755 {
            return Ok(());
        }
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(path, perms).map_err(|err| XdevError::io(path, &err))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn extract_fat_slice(bytes: &[u8], target_cputype: Option<u32>) -> Result<&[u8], XdevError> {
    let arch_count = usize::try_from(read_be_u32(bytes, 4)?).unwrap_or(0);
    if arch_count == 0 || arch_count > FAT_ARCHS_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid universal Mach-O slice count: {arch_count}"),
        ));
    }
    let wanted = target_cputype.unwrap_or(CPU_TYPE_ARM64);
    let mut fallback: Option<&[u8]> = None;
    for idx in 0..arch_count {
        let base = 8usize.saturating_add(idx.saturating_mul(20));
        let cpu = read_be_u32(bytes, base)?;
        let off = usize::try_from(read_be_u32(bytes, base + 8)?).unwrap_or(usize::MAX);
        let size = usize::try_from(read_be_u32(bytes, base + 12)?).unwrap_or(usize::MAX);
        let Some(slice) = off.checked_add(size).and_then(|end| bytes.get(off..end)) else {
            continue;
        };
        if cpu == wanted {
            return Ok(slice);
        }
        if fallback.is_none() {
            fallback = Some(slice);
        }
    }
    if target_cputype.is_some() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "universal Mach-O lacks requested {} slice",
                cputype_name(wanted)
            ),
        ));
    }
    fallback.ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            "universal Mach-O contains no valid slice",
        )
    })
}

fn scan_thin_macho(
    bytes: &[u8],
    expected_ident: &str,
    expected_cputype: Option<u32>,
) -> Result<ThinLayout, XdevError> {
    let magic = read_le_u32(bytes, 0)?;
    if magic != MH_MAGIC_64 {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "binary is not a 64-bit little-endian Mach-O executable or dylib",
        ));
    }
    let cputype = read_le_u32(bytes, 4)?;
    if let Some(req) = expected_cputype
        && cputype != req
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "Mach-O architecture mismatch: expected {}, got {}",
                cputype_name(req),
                cputype_name(cputype)
            ),
        ));
    }
    let filetype = read_le_u32(bytes, 12)?;
    let ncmds = read_le_u32(bytes, 16)?;
    let sizeofcmds = read_le_u32(bytes, 20)?;
    let cmds_end = 32usize.saturating_add(usize::try_from(sizeofcmds).unwrap_or(usize::MAX));
    if cmds_end > bytes.len() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Mach-O load commands extend past EOF",
        ));
    }

    let mut layout = ThinLayout {
        filetype,
        ncmds,
        sizeofcmds,
        code_signature: None,
        text_range: None,
        linkedit: None,
        min_section_off: bytes.len(),
        max_non_linkedit_end: 0,
    };
    scan_load_commands(bytes, ncmds, cmds_end, expected_ident, &mut layout)?;
    Ok(layout)
}

fn scan_load_commands(
    bytes: &[u8],
    ncmds: u32,
    cmds_end: usize,
    expected_ident: &str,
    layout: &mut ThinLayout,
) -> Result<(), XdevError> {
    let mut cursor = 32usize;
    for _ in 0..ncmds {
        if cursor.saturating_add(8) > cmds_end {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "truncated Mach-O load command table",
            ));
        }
        let cmd = read_le_u32(bytes, cursor)?;
        let cmdsize = usize::try_from(read_le_u32(bytes, cursor + 4)?).unwrap_or(0);
        if cmdsize < 8 || cursor.saturating_add(cmdsize) > cmds_end {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "invalid Mach-O load command size",
            ));
        }
        if cmd == LC_CODE_SIGNATURE && cmdsize >= 16 {
            let dataoff = usize::try_from(read_le_u32(bytes, cursor + 8)?).unwrap_or(usize::MAX);
            let datasize = usize::try_from(read_le_u32(bytes, cursor + 12)?).unwrap_or(0);
            if datasize > 0 {
                let (has_simulator_entitlements, ident_matches) =
                    inspect_superblob_slots(bytes, dataoff, datasize, expected_ident);
                layout.code_signature = Some(CodeSigLoc {
                    cmd_offset: cursor,
                    dataoff,
                    datasize,
                    has_simulator_entitlements,
                    ident_matches,
                });
            }
        } else if cmd == LC_SEGMENT_64 && cmdsize >= 72 {
            scan_segment_64(bytes, cursor, cmdsize, layout)?;
        }
        cursor = cursor.saturating_add(cmdsize);
    }
    Ok(())
}

fn inspect_superblob_slots(
    bytes: &[u8],
    dataoff: usize,
    datasize: usize,
    expected_ident: &str,
) -> (bool, bool) {
    let Some(sb) = dataoff
        .checked_add(datasize)
        .and_then(|end| bytes.get(dataoff..end))
    else {
        return (false, false);
    };
    if read_be_u32(sb, 0).ok() != Some(CSMAGIC_EMBEDDED_SIGNATURE) {
        return (false, false);
    }
    let count = usize::try_from(read_be_u32(sb, 8).unwrap_or(0))
        .unwrap_or(0)
        .min(SUPERBLOB_COUNT_MAX);
    let mut has_cd = false;
    let mut has_xml = false;
    let mut has_der = false;
    let mut ident_matches = false;
    for idx in 0..count {
        let entry_off =
            SUPERBLOB_BASE_HEADER_LEN.saturating_add(idx.saturating_mul(SUPERBLOB_INDEX_LEN));
        let (Ok(slot_type), Ok(slot_off_u32)) = (
            read_be_u32(sb, entry_off),
            read_be_u32(sb, entry_off.saturating_add(4)),
        ) else {
            break;
        };
        let slot_off = usize::try_from(slot_off_u32).unwrap_or(usize::MAX);
        match slot_type {
            CSSLOT_CODEDIRECTORY => {
                if read_be_u32(sb, slot_off).ok() == Some(CSMAGIC_CODEDIRECTORY) {
                    has_cd = true;
                    ident_matches = superblob_cd_ident_matches(sb, slot_off, expected_ident);
                }
            }
            CSSLOT_ENTITLEMENTS => {
                has_xml = read_be_u32(sb, slot_off).ok() == Some(CSMAGIC_EMBEDDED_ENTITLEMENTS);
            }
            CSSLOT_DER_ENTITLEMENTS => {
                has_der = read_be_u32(sb, slot_off).ok() == Some(CSMAGIC_EMBEDDED_DER_ENTITLEMENTS);
            }
            _ => {}
        }
    }
    (has_cd && has_xml && has_der, ident_matches)
}

fn superblob_cd_ident_matches(sb: &[u8], cd_off: usize, expected_ident: &str) -> bool {
    let Ok(ident_off_u32) = read_be_u32(sb, cd_off.saturating_add(20)) else {
        return false;
    };
    let Some(abs_ident) = usize::try_from(ident_off_u32)
        .ok()
        .and_then(|rel| cd_off.checked_add(rel))
    else {
        return false;
    };
    sb.get(abs_ident..)
        .and_then(|tail| tail.strip_prefix(expected_ident.as_bytes()))
        .is_some_and(|rest| rest.first() == Some(&0))
}

fn scan_segment_64(
    bytes: &[u8],
    cursor: usize,
    cmdsize: usize,
    layout: &mut ThinLayout,
) -> Result<(), XdevError> {
    let segname_raw = bytes.get(cursor + 8..cursor + 24).unwrap_or(&[]);
    let segname_len = segname_raw
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(segname_raw.len());
    let segname = segname_raw.get(..segname_len).unwrap_or(&[]);
    let vmsize = read_le_u64(bytes, cursor + 32)?;
    let fileoff = read_le_u64(bytes, cursor + 40)?;
    let filesize = read_le_u64(bytes, cursor + 48)?;
    if segname == b"__TEXT" {
        layout.text_range = Some((fileoff, filesize));
    } else if segname == b"__LINKEDIT" {
        layout.linkedit = Some(LinkeditLoc {
            cmd_offset: cursor,
            vmsize,
            fileoff,
            filesize,
        });
    }
    if segname != b"__LINKEDIT" && filesize > 0 {
        layout.max_non_linkedit_end = layout
            .max_non_linkedit_end
            .max(fileoff.saturating_add(filesize));
    }

    let nsects = usize::try_from(read_le_u32(bytes, cursor + 64)?).unwrap_or(0);
    for idx in 0..nsects {
        let sect_off = cursor
            .saturating_add(72)
            .saturating_add(idx.saturating_mul(80));
        if sect_off.saturating_add(80) > cursor.saturating_add(cmdsize) {
            break;
        }
        let sec_fileoff = usize::try_from(read_le_u32(bytes, sect_off + 48)?).unwrap_or(0);
        if sec_fileoff > 0 && sec_fileoff < layout.min_section_off {
            layout.min_section_off = sec_fileoff;
        }
    }
    Ok(())
}

struct CodeRegion<'a> {
    base_bytes: &'a [u8],
    sig_offset: usize,
    cmd_offset: usize,
    is_replacing: bool,
}

struct EntitlementBlobs {
    xml: Vec<u8>,
    der: Vec<u8>,
}

fn write_adhoc_signature(
    bytes: &[u8],
    layout: &ThinLayout,
    identifier: &str,
    blobs: CodeDirBlobs<'_>,
) -> Result<Vec<u8>, XdevError> {
    let linkedit = layout.linkedit.ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("Mach-O missing __LINKEDIT segment for {identifier}"),
        )
    })?;
    let region = prepare_code_region(bytes, layout, linkedit, identifier)?;

    let n_special = usize::try_from(blobs.special_slot_count()).unwrap_or(0);
    let n_code_slots = region.sig_offset.div_ceil(CODE_PAGE_SIZE);
    let hash_offset = CD_FIXED_HEADER_LEN
        .saturating_add(identifier.len().saturating_add(1))
        .saturating_add(n_special.saturating_mul(CS_SHA256_LEN));
    let cd_len = hash_offset.saturating_add(n_code_slots.saturating_mul(CS_SHA256_LEN));
    let superblob_len = compute_superblob_len(cd_len, blobs);

    let sig_off_u32 = u32::try_from(region.sig_offset)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "Mach-O binary exceeds 4 GiB"))?;
    let sig_size_u32 = u32::try_from(superblob_len)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "CodeDirectory exceeds 4 GiB"))?;

    let mut out = Vec::with_capacity(region.sig_offset.saturating_add(superblob_len));
    out.extend_from_slice(region.base_bytes);
    out.resize(region.sig_offset, 0);

    let patch = SigPatch {
        cmd_offset: region.cmd_offset,
        is_replacing: region.is_replacing,
        sig_off_u32,
        sig_size_u32,
    };
    patch_header_for_codesign(&mut out, layout, linkedit, patch)?;
    let cd_blob = build_code_directory(&out, layout, identifier, region.sig_offset, blobs)?;
    write_superblob(&mut out, superblob_len, &cd_blob, blobs)?;
    Ok(out)
}

fn prepare_code_region<'a>(
    bytes: &'a [u8],
    layout: &ThinLayout,
    linkedit: LinkeditLoc,
    identifier: &str,
) -> Result<CodeRegion<'a>, XdevError> {
    if let Some(existing) = layout.code_signature {
        let dataoff_u64 = u64::try_from(existing.dataoff).map_err(|_| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "LC_CODE_SIGNATURE offset overflow",
            )
        })?;
        if dataoff_u64 < linkedit.fileoff || dataoff_u64 < layout.max_non_linkedit_end {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("LC_CODE_SIGNATURE precedes __LINKEDIT data in {identifier}"),
            ));
        }
        let sig_end = existing
            .dataoff
            .checked_add(existing.datasize)
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidManifest,
                    "LC_CODE_SIGNATURE bounds overflow",
                )
            })?;
        let Some(tail) = bytes.get(sig_end..) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "LC_CODE_SIGNATURE extends past EOF",
            ));
        };
        if tail.len() >= 16 || tail.iter().any(|&b| b != 0) {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("existing LC_CODE_SIGNATURE is not trailing in {identifier}"),
            ));
        }
        let base_bytes = bytes.get(..existing.dataoff).ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "LC_CODE_SIGNATURE out of bounds",
            )
        })?;
        return Ok(CodeRegion {
            base_bytes,
            sig_offset: align_up(base_bytes.len(), 16),
            cmd_offset: existing.cmd_offset,
            is_replacing: true,
        });
    }

    let cmds_end = 32usize.saturating_add(usize::try_from(layout.sizeofcmds).unwrap_or(usize::MAX));
    let Some(pad_slice) = bytes.get(cmds_end..cmds_end.saturating_add(16)) else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "insufficient Mach-O header padding for LC_CODE_SIGNATURE",
        ));
    };
    if cmds_end.saturating_add(16) > layout.min_section_off || pad_slice.iter().any(|&b| b != 0) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("no 16-byte header padding available for LC_CODE_SIGNATURE in {identifier}"),
        ));
    }

    let linkedit_end =
        usize::try_from(linkedit.fileoff.saturating_add(linkedit.filesize)).unwrap_or(bytes.len());
    let sig_offset = align_up(bytes.len().max(linkedit_end), 16);
    Ok(CodeRegion {
        base_bytes: bytes,
        sig_offset,
        cmd_offset: cmds_end,
        is_replacing: false,
    })
}

fn build_optional_entitlement_blobs(
    entitlements: Option<&SimulatorEntitlements>,
) -> Result<Option<EntitlementBlobs>, XdevError> {
    entitlements
        .map(|ent| build_entitlement_blobs(&ent.to_dictionary()))
        .transpose()
}

fn build_entitlement_blobs(
    entitlements: &plist::Dictionary,
) -> Result<EntitlementBlobs, XdevError> {
    let xml = encode_xml_plist(&plist::Value::Dictionary(entitlements.clone()))?;
    // DER form: [APPLICATION 16] { INTEGER 1, <dictionary> }.
    let mut inner = vec![0x02, 0x01, 0x01];
    inner.extend_from_slice(&der_dictionary(entitlements, 0)?);
    Ok(EntitlementBlobs {
        xml: signature_blob(CSMAGIC_EMBEDDED_ENTITLEMENTS, &xml)?,
        der: signature_blob(CSMAGIC_EMBEDDED_DER_ENTITLEMENTS, &der_tlv(0x70, &inner))?,
    })
}

fn signature_blob(magic: u32, payload: &[u8]) -> Result<Vec<u8>, XdevError> {
    let len = 8usize.saturating_add(payload.len());
    let len_u32 = u32::try_from(len)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "entitlements exceed 4 GiB"))?;
    let mut blob = Vec::with_capacity(len);
    blob.extend_from_slice(&magic.to_be_bytes());
    blob.extend_from_slice(&len_u32.to_be_bytes());
    blob.extend_from_slice(payload);
    Ok(blob)
}

/// Encodes a dictionary with its entries sorted by UTF-8 key, as the DER form requires.
fn der_dictionary(dict: &plist::Dictionary, depth: usize) -> Result<Vec<u8>, XdevError> {
    let mut sorted: Vec<_> = dict.iter().collect();
    sorted.sort_by_key(|(key, _)| *key);
    let mut entries = Vec::new();
    for (key, value) in sorted {
        append_der_pair(
            &mut entries,
            key,
            &der_value(value, depth.saturating_add(1))?,
        );
    }
    Ok(der_tlv(0xb0, &entries))
}

fn der_value(value: &plist::Value, depth: usize) -> Result<Vec<u8>, XdevError> {
    if depth > ENTITLEMENTS_DEPTH_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("entitlements are nested deeper than {ENTITLEMENTS_DEPTH_MAX} levels"),
        ));
    }
    match value {
        plist::Value::Boolean(flag) => Ok(der_bool(*flag).to_vec()),
        plist::Value::String(text) => Ok(der_utf8(text)),
        plist::Value::Dictionary(dict) => der_dictionary(dict, depth),
        plist::Value::Array(items) => {
            let mut body = Vec::new();
            for item in items {
                body.extend_from_slice(&der_value(item, depth.saturating_add(1))?);
            }
            Ok(der_tlv(0x30, &body))
        }
        plist::Value::Integer(number) => number
            .as_signed()
            .map(der_integer)
            .ok_or_else(unsupported_entitlement),
        _ => Err(unsupported_entitlement()),
    }
}

fn unsupported_entitlement() -> XdevError {
    XdevError::new(
        ErrorCode::InvalidManifest,
        "entitlements may only hold strings, booleans, 64-bit integers, arrays, and dictionaries",
    )
}

/// Encodes the shortest two's complement form of `number`.
fn der_integer(number: i64) -> Vec<u8> {
    let bytes = number.to_be_bytes();
    let mut body = bytes.as_slice();
    while let [first, rest @ ..] = body
        && let Some(next) = rest.first()
        && ((*first == 0x00 && next & 0x80 == 0) || (*first == 0xff && next & 0x80 != 0))
    {
        body = rest;
    }
    der_tlv(0x02, body)
}

fn append_der_pair(out: &mut Vec<u8>, key: &str, value_tlv: &[u8]) {
    let key_tlv = der_utf8(key);
    let mut pair = Vec::with_capacity(key_tlv.len().saturating_add(value_tlv.len()));
    pair.extend_from_slice(&key_tlv);
    pair.extend_from_slice(value_tlv);
    out.extend_from_slice(&der_tlv(0x30, &pair));
}

fn der_utf8(text: &str) -> Vec<u8> {
    der_tlv(0x0c, text.as_bytes())
}

const fn der_bool(val: bool) -> [u8; 3] {
    [0x01, 0x01, if val { 0xff } else { 0x00 }]
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5usize.saturating_add(body.len()));
    out.push(tag);
    der_encode_len(&mut out, body.len());
    out.extend_from_slice(body);
    out
}

fn der_encode_len(out: &mut Vec<u8>, len: usize) {
    if let Ok(short) = u8::try_from(len)
        && short < 0x80
    {
        out.push(short);
        return;
    }
    let be = u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes();
    let first_nz = be.iter().position(|&b| b != 0).unwrap_or(7);
    let tail = be.get(first_nz..).unwrap_or(&[]);
    if let Ok(count) = u8::try_from(tail.len()) {
        out.push(0x80 | count);
        out.extend_from_slice(tail);
    }
}

fn compute_superblob_len(cd_len: usize, blobs: CodeDirBlobs<'_>) -> usize {
    if let (Some(xml), Some(der)) = (blobs.xml_entitlements, blobs.der_entitlements) {
        SUPERBLOB_BASE_HEADER_LEN
            .saturating_add(3usize.saturating_mul(SUPERBLOB_INDEX_LEN))
            .saturating_add(cd_len)
            .saturating_add(xml.len())
            .saturating_add(der.len())
    } else {
        SUPERBLOB_BASE_HEADER_LEN
            .saturating_add(SUPERBLOB_INDEX_LEN)
            .saturating_add(cd_len)
    }
}

fn patch_header_for_codesign(
    out: &mut [u8],
    layout: &ThinLayout,
    linkedit: LinkeditLoc,
    patch: SigPatch,
) -> Result<(), XdevError> {
    if !patch.is_replacing {
        write_le_u32(out, 16, layout.ncmds.saturating_add(1))?;
        write_le_u32(out, 20, layout.sizeofcmds.saturating_add(16))?;
        write_le_u32(out, patch.cmd_offset, LC_CODE_SIGNATURE)?;
        write_le_u32(out, patch.cmd_offset.saturating_add(4), 16)?;
    }
    write_le_u32(out, patch.cmd_offset.saturating_add(8), patch.sig_off_u32)?;
    write_le_u32(out, patch.cmd_offset.saturating_add(12), patch.sig_size_u32)?;

    let new_end = u64::from(patch.sig_off_u32).saturating_add(u64::from(patch.sig_size_u32));
    let new_filesize = new_end.saturating_sub(linkedit.fileoff);
    let aligned_vmsize = align_up_u64(new_filesize, CODE_PAGE_SIZE as u64);
    let new_vmsize = linkedit.vmsize.max(aligned_vmsize);
    write_le_u64(out, linkedit.cmd_offset.saturating_add(32), new_vmsize)?;
    write_le_u64(out, linkedit.cmd_offset.saturating_add(48), new_filesize)?;
    Ok(())
}

fn build_code_directory(
    code_bytes: &[u8],
    layout: &ThinLayout,
    identifier: &str,
    sig_offset: usize,
    blobs: CodeDirBlobs<'_>,
) -> Result<Vec<u8>, XdevError> {
    let n_special = blobs.special_slot_count();
    let flags = if blobs.is_linker_signed {
        CS_ADHOC_LINKER_SIGNED
    } else {
        CS_ADHOC
    };
    let ident_len = identifier.len().saturating_add(1);
    let special_bytes = usize::try_from(n_special)
        .unwrap_or(0)
        .saturating_mul(CS_SHA256_LEN);
    let hash_offset_usize = CD_FIXED_HEADER_LEN
        .saturating_add(ident_len)
        .saturating_add(special_bytes);
    let n_code_slots = sig_offset.div_ceil(CODE_PAGE_SIZE);
    let cd_len = hash_offset_usize.saturating_add(n_code_slots.saturating_mul(CS_SHA256_LEN));

    let cd_len_u32 = u32::try_from(cd_len)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "CodeDirectory exceeds 4 GiB"))?;
    let hash_offset = u32::try_from(hash_offset_usize)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "identifier exceeds 4 GiB"))?;
    let n_code_slots_u32 = u32::try_from(n_code_slots)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "page slot count exceeds u32"))?;

    let mut cd = Vec::with_capacity(cd_len);
    write_codedir_header(
        &mut cd,
        layout,
        cd_len_u32,
        flags,
        hash_offset,
        n_special,
        n_code_slots_u32,
        sig_offset,
    );
    cd.extend_from_slice(identifier.as_bytes());
    cd.push(0);

    cd.resize(hash_offset_usize, 0);
    let mut write_slot =
        |slot, digest: &[u8]| write_special_slot(&mut cd, hash_offset_usize, slot, digest);
    if let Some(seal) = &blobs.seal {
        write_slot(CSSLOT_INFO_PLIST, &seal.info_plist)?;
        write_slot(CSSLOT_RESOURCES, &seal.resources)?;
    }
    if let Some((xml, der)) = blobs.entitlement_pair() {
        write_slot(CSSLOT_ENTITLEMENTS, &Sha256::digest(xml))?;
        write_slot(CSSLOT_DER_ENTITLEMENTS, &Sha256::digest(der))?;
    }
    for chunk in code_bytes.chunks(CODE_PAGE_SIZE) {
        let digest = Sha256::digest(chunk);
        cd.extend_from_slice(&digest);
    }
    Ok(cd)
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps directly onto fixed Big-Endian CS_CodeDirectory header fields"
)]
fn write_codedir_header(
    cd: &mut Vec<u8>,
    layout: &ThinLayout,
    cd_len_u32: u32,
    flags: u32,
    hash_offset: u32,
    n_special: u32,
    n_code_slots_u32: u32,
    sig_offset: usize,
) {
    let (exec_base, exec_limit) = layout.text_range.unwrap_or((0, 0));
    let exec_flags: u64 = u64::from(layout.filetype == MH_EXECUTE);
    cd.extend_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
    cd.extend_from_slice(&cd_len_u32.to_be_bytes());
    cd.extend_from_slice(&CD_VERSION_EXEC_SEG.to_be_bytes());
    cd.extend_from_slice(&flags.to_be_bytes());
    cd.extend_from_slice(&hash_offset.to_be_bytes());
    cd.extend_from_slice(&CD_FIXED_HEADER_LEN_U32.to_be_bytes());
    cd.extend_from_slice(&n_special.to_be_bytes());
    cd.extend_from_slice(&n_code_slots_u32.to_be_bytes());
    let limit32 = u32::try_from(sig_offset).unwrap_or(u32::MAX);
    cd.extend_from_slice(&limit32.to_be_bytes());
    cd.extend_from_slice(&[32u8, 2u8, 0u8, CODE_PAGE_SHIFT]);
    cd.extend_from_slice(&[0u8; 16]); // spare2, scatterOffset, teamOffset, spare3
    let limit64 = if sig_offset > u32::MAX as usize {
        u64::try_from(sig_offset).unwrap_or(0)
    } else {
        0
    };
    cd.extend_from_slice(&limit64.to_be_bytes());
    cd.extend_from_slice(&exec_base.to_be_bytes());
    cd.extend_from_slice(&exec_limit.to_be_bytes());
    cd.extend_from_slice(&exec_flags.to_be_bytes());
    cd.resize(CD_FIXED_HEADER_LEN, 0);
}

fn write_special_slot(
    cd: &mut [u8],
    hash_offset: usize,
    slot: u32,
    digest: &[u8],
) -> Result<(), XdevError> {
    let slot_bytes = usize::try_from(slot)
        .unwrap_or(0)
        .saturating_mul(CS_SHA256_LEN);
    let slot_start = hash_offset.checked_sub(slot_bytes).ok_or_else(|| {
        XdevError::new(ErrorCode::InvalidManifest, "special slot offset underflow")
    })?;
    let slot_end = slot_start.saturating_add(CS_SHA256_LEN);
    let dst = cd.get_mut(slot_start..slot_end).ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            "special slot range out of bounds",
        )
    })?;
    dst.copy_from_slice(digest);
    Ok(())
}

fn write_superblob(
    out: &mut Vec<u8>,
    superblob_len: usize,
    cd_blob: &[u8],
    blobs: CodeDirBlobs<'_>,
) -> Result<(), XdevError> {
    let sb_len_u32 = u32::try_from(superblob_len)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "SuperBlob exceeds 4 GiB"))?;
    out.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
    out.extend_from_slice(&sb_len_u32.to_be_bytes());

    if let (Some(xml), Some(der)) = (blobs.xml_entitlements, blobs.der_entitlements) {
        let header_len =
            SUPERBLOB_BASE_HEADER_LEN.saturating_add(3usize.saturating_mul(SUPERBLOB_INDEX_LEN));
        let cd_off = u32::try_from(header_len)
            .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "SuperBlob exceeds 4 GiB"))?;
        let xml_off = u32::try_from(header_len.saturating_add(cd_blob.len()))
            .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "SuperBlob exceeds 4 GiB"))?;
        let der_off = u32::try_from(
            header_len
                .saturating_add(cd_blob.len())
                .saturating_add(xml.len()),
        )
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "SuperBlob exceeds 4 GiB"))?;
        out.extend_from_slice(&3u32.to_be_bytes());
        out.extend_from_slice(&CSSLOT_CODEDIRECTORY.to_be_bytes());
        out.extend_from_slice(&cd_off.to_be_bytes());
        out.extend_from_slice(&CSSLOT_ENTITLEMENTS.to_be_bytes());
        out.extend_from_slice(&xml_off.to_be_bytes());
        out.extend_from_slice(&CSSLOT_DER_ENTITLEMENTS.to_be_bytes());
        out.extend_from_slice(&der_off.to_be_bytes());
        out.extend_from_slice(cd_blob);
        out.extend_from_slice(xml);
        out.extend_from_slice(der);
        return Ok(());
    }

    let cd_off =
        u32::try_from(SUPERBLOB_BASE_HEADER_LEN.saturating_add(SUPERBLOB_INDEX_LEN)).unwrap_or(20);
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&CSSLOT_CODEDIRECTORY.to_be_bytes());
    out.extend_from_slice(&cd_off.to_be_bytes());
    out.extend_from_slice(cd_blob);
    Ok(())
}

const fn align_up(val: usize, align: usize) -> usize {
    let mask = align.saturating_sub(1);
    val.saturating_add(mask) & !mask
}

const fn align_up_u64(val: u64, align: u64) -> u64 {
    let mask = align.saturating_sub(1);
    val.saturating_add(mask) & !mask
}

const fn cputype_name(cpu: u32) -> &'static str {
    match cpu {
        CPU_TYPE_X86_64 => "x86_64",
        CPU_TYPE_ARM64 => "arm64",
        _ => "unknown",
    }
}

fn read_le_u32(buf: &[u8], offset: usize) -> Result<u32, XdevError> {
    let slice = buf
        .get(offset..offset.saturating_add(4))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "unexpected EOF reading Mach-O u32",
            )
        })?;
    Ok(u32::from_le_bytes(slice))
}

fn read_le_u64(buf: &[u8], offset: usize) -> Result<u64, XdevError> {
    let slice = buf
        .get(offset..offset.saturating_add(8))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "unexpected EOF reading Mach-O u64",
            )
        })?;
    Ok(u64::from_le_bytes(slice))
}

fn read_be_u32(buf: &[u8], offset: usize) -> Result<u32, XdevError> {
    let slice = buf
        .get(offset..offset.saturating_add(4))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| {
            XdevError::new(ErrorCode::InvalidManifest, "unexpected EOF reading fat u32")
        })?;
    Ok(u32::from_be_bytes(slice))
}

fn write_le_u32(buf: &mut [u8], offset: usize, val: u32) -> Result<(), XdevError> {
    let dst = buf
        .get_mut(offset..offset.saturating_add(4))
        .ok_or_else(|| XdevError::new(ErrorCode::InvalidManifest, "Mach-O write out of bounds"))?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

fn write_le_u64(buf: &mut [u8], offset: usize, val: u64) -> Result<(), XdevError> {
    let dst = buf
        .get_mut(offset..offset.saturating_add(8))
        .ok_or_else(|| XdevError::new(ErrorCode::InvalidManifest, "Mach-O write out of bounds"))?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn build_synthetic_segment_macho(cputype: u32, signed: bool) -> Vec<u8> {
        let mut cmds = Vec::new();
        // __TEXT (fileoff=0, filesize=4096, 1 section at offset=4096)
        cmds.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        cmds.extend_from_slice(&(72u32 + 80).to_le_bytes());
        let mut text_name = [0u8; 16];
        text_name[..6].copy_from_slice(b"__TEXT");
        cmds.extend_from_slice(&text_name);
        cmds.extend_from_slice(&0x0001_0000_0000u64.to_le_bytes()); // vmaddr
        cmds.extend_from_slice(&4096u64.to_le_bytes()); // vmsize
        cmds.extend_from_slice(&0u64.to_le_bytes()); // fileoff
        cmds.extend_from_slice(&4096u64.to_le_bytes()); // filesize
        cmds.extend_from_slice(&5u32.to_le_bytes());
        cmds.extend_from_slice(&5u32.to_le_bytes());
        cmds.extend_from_slice(&1u32.to_le_bytes()); // nsects
        cmds.extend_from_slice(&0u32.to_le_bytes());
        let mut sect = [0u8; 80];
        sect[48..52].copy_from_slice(&4096u32.to_le_bytes());
        cmds.extend_from_slice(&sect);

        // __LINKEDIT (fileoff=4096, filesize=64)
        cmds.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        cmds.extend_from_slice(&72u32.to_le_bytes());
        let mut le_name = [0u8; 16];
        le_name[..10].copy_from_slice(b"__LINKEDIT");
        cmds.extend_from_slice(&le_name);
        cmds.extend_from_slice(&0x0001_0000_1000u64.to_le_bytes());
        cmds.extend_from_slice(&4096u64.to_le_bytes());
        cmds.extend_from_slice(&4096u64.to_le_bytes());
        cmds.extend_from_slice(&64u64.to_le_bytes());
        cmds.extend_from_slice(&[0u8; 16]);

        let mut ncmds = 2u32;
        if signed {
            ncmds += 1;
            cmds.extend_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
            cmds.extend_from_slice(&16u32.to_le_bytes());
            cmds.extend_from_slice(&4160u32.to_le_bytes());
            cmds.extend_from_slice(&32u32.to_le_bytes());
        }

        let mut out = Vec::new();
        out.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
        out.extend_from_slice(&cputype.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&MH_EXECUTE.to_le_bytes());
        out.extend_from_slice(&ncmds.to_le_bytes());
        out.extend_from_slice(&u32::try_from(cmds.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&[0u8; 8]);
        out.extend_from_slice(&cmds);
        out.resize(4096 + 64, 0);
        if signed {
            out.resize(4160 + 32, 0xaa);
        }
        out
    }

    #[test]
    fn signs_unsigned_x86_64_macho_with_valid_112_byte_codedirectory_and_page_hashes() {
        let dir = TempDir::new().unwrap();
        let unsigned = build_synthetic_segment_macho(CPU_TYPE_X86_64, false);
        let (signed, was_signed, was_thinned) =
            adhoc_sign_macho_bytes(&unsigned, "Lakeside", Some(CPU_TYPE_X86_64)).unwrap();
        assert!(was_signed);
        assert!(!was_thinned);

        let bin_path = dir.path().join("Lakeside");
        fs::write(&bin_path, &signed).unwrap();
        let inspected =
            inspect_macho_file_for_cputype(&bin_path, Some(CPU_TYPE_X86_64), false).unwrap();
        assert_eq!(inspected.cputype, CPU_TYPE_X86_64);
        assert!(inspected.has_code_signature);

        // Verify SuperBlob, 112-byte CodeDirectory fixed header, and SHA-256 page digests.
        let sig_off = usize::try_from(read_le_u32(&signed, 32 + 152 + 72 + 8).unwrap()).unwrap();
        assert_eq!(
            read_be_u32(&signed, sig_off).unwrap(),
            CSMAGIC_EMBEDDED_SIGNATURE
        );
        let cd_off =
            sig_off + usize::try_from(read_be_u32(&signed, sig_off + 16).unwrap()).unwrap();
        assert_eq!(read_be_u32(&signed, cd_off).unwrap(), CSMAGIC_CODEDIRECTORY);
        assert_eq!(read_be_u32(&signed, cd_off + 20).unwrap(), 112);
        let hash_off = usize::try_from(read_be_u32(&signed, cd_off + 16).unwrap()).unwrap();
        let n_slots = usize::try_from(read_be_u32(&signed, cd_off + 28).unwrap()).unwrap();
        assert_eq!(n_slots, sig_off.div_ceil(CODE_PAGE_SIZE));
        let expected_page0 = Sha256::digest(&signed[..CODE_PAGE_SIZE.min(sig_off)]);
        assert_eq!(
            &signed[cd_off + hash_off..cd_off + hash_off + 32],
            expected_page0.as_slice()
        );

        // Signing an already-signed binary is a no-op.
        let (second, second_signed, _) =
            adhoc_sign_macho_bytes(&signed, "Lakeside", Some(CPU_TYPE_X86_64)).unwrap();
        assert!(!second_signed);
        assert_eq!(second, signed);
    }

    fn build_fat_binary(slice_a: (u32, &[u8]), slice_b: (u32, &[u8])) -> Vec<u8> {
        let off1 = 4096u32;
        let off2 = off1 + u32::try_from(slice_a.1.len()).unwrap() + 16;
        let mut fat = Vec::new();
        fat.extend_from_slice(&FAT_MAGIC_BE.to_be_bytes());
        fat.extend_from_slice(&2u32.to_be_bytes());
        fat.extend_from_slice(&slice_a.0.to_be_bytes());
        fat.extend_from_slice(&0u32.to_be_bytes());
        fat.extend_from_slice(&off1.to_be_bytes());
        fat.extend_from_slice(&u32::try_from(slice_a.1.len()).unwrap().to_be_bytes());
        fat.extend_from_slice(&12u32.to_be_bytes());
        fat.extend_from_slice(&slice_b.0.to_be_bytes());
        fat.extend_from_slice(&3u32.to_be_bytes());
        fat.extend_from_slice(&off2.to_be_bytes());
        fat.extend_from_slice(&u32::try_from(slice_b.1.len()).unwrap().to_be_bytes());
        fat.extend_from_slice(&12u32.to_be_bytes());
        fat.resize(off1 as usize, 0);
        fat.extend_from_slice(slice_a.1);
        fat.resize(off2 as usize, 0);
        fat.extend_from_slice(slice_b.1);
        fat
    }

    #[test]
    fn thins_and_signs_universal_framework_when_target_slice_unsigned() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Lakeside.app");
        let fws = app.join("Frameworks/hermesvm.framework");
        fs::create_dir_all(&fws).unwrap();

        fs::write(
            app.join("Lakeside"),
            build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
        )
        .unwrap();

        let signed_arm64 = build_synthetic_segment_macho(CPU_TYPE_ARM64, true);
        let unsigned_x64 = build_synthetic_segment_macho(CPU_TYPE_X86_64, false);
        let fat = build_fat_binary(
            (CPU_TYPE_ARM64, &signed_arm64),
            (CPU_TYPE_X86_64, &unsigned_x64),
        );
        let fat_len = fat.len();
        fs::write(fws.join("hermesvm"), &fat).unwrap();

        let report = adhoc_sign_app_bundle(&app, "Lakeside", CPU_TYPE_X86_64).unwrap();
        assert_eq!(report.binaries_checked, 2);
        assert_eq!(report.binaries_signed, 2);
        assert_eq!(report.thinned_binaries, 1);
        assert!(report.bytes_saved > 0);
        assert!(fs::read(fws.join("hermesvm")).unwrap().len() < fat_len);

        let fw_info =
            inspect_macho_file_for_cputype(&fws.join("hermesvm"), Some(CPU_TYPE_X86_64), false)
                .unwrap();
        assert_eq!(fw_info.cputype, CPU_TYPE_X86_64);
        assert!(fw_info.has_code_signature);
    }

    #[test]
    fn thins_universal_framework_when_both_slices_already_signed() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Lakeside.app");
        let fws = app.join("Frameworks/React.framework");
        fs::create_dir_all(&fws).unwrap();

        let (signed_app, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "Lakeside",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        fs::write(app.join("Lakeside"), &signed_app).unwrap();

        let (signed_arm64, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_ARM64, false),
            "React",
            Some(CPU_TYPE_ARM64),
        )
        .unwrap();
        let (signed_x64, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "React",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        let fat = build_fat_binary(
            (CPU_TYPE_ARM64, &signed_arm64),
            (CPU_TYPE_X86_64, &signed_x64),
        );
        let fat_len = fat.len();
        fs::write(fws.join("React"), &fat).unwrap();

        let (direct, direct_signed, direct_thinned) =
            adhoc_sign_macho_bytes(&fat, "React", Some(CPU_TYPE_X86_64)).unwrap();
        assert!(!direct_signed);
        assert!(direct_thinned);
        assert_eq!(direct, signed_x64);

        let report = adhoc_sign_app_bundle(&app, "Lakeside", CPU_TYPE_X86_64).unwrap();
        assert_eq!(report.binaries_checked, 2);
        assert_eq!(report.binaries_signed, 0);
        assert_eq!(report.thinned_binaries, 1);
        assert_eq!(report.stripped_entries, 0);
        let expected_saved = u64::try_from(fat_len - signed_x64.len()).unwrap();
        assert!(expected_saved > 0);
        assert_eq!(report.bytes_saved, expected_saved);

        let react_path = fws.join("React");
        let thinned = fs::read(&react_path).unwrap();
        assert!(thinned.len() < fat_len);
        assert_eq!(thinned, signed_x64);

        let fw_info =
            inspect_macho_file_for_cputype(&react_path, Some(CPU_TYPE_X86_64), false).unwrap();
        assert_eq!(fw_info.cputype, CPU_TYPE_X86_64);
        assert!(fw_info.has_code_signature);

        // Verify page 0 SHA-256 digest inside LC_CODE_SIGNATURE remained valid after thinning.
        let sig_off = usize::try_from(read_le_u32(&thinned, 32 + 152 + 72 + 8).unwrap()).unwrap();
        assert_eq!(
            read_be_u32(&thinned, sig_off).unwrap(),
            CSMAGIC_EMBEDDED_SIGNATURE
        );
        let cd_off =
            sig_off + usize::try_from(read_be_u32(&thinned, sig_off + 16).unwrap()).unwrap();
        assert_eq!(
            read_be_u32(&thinned, cd_off).unwrap(),
            CSMAGIC_CODEDIRECTORY
        );
        let hash_off = usize::try_from(read_be_u32(&thinned, cd_off + 16).unwrap()).unwrap();
        let expected_page0 = Sha256::digest(&thinned[..CODE_PAGE_SIZE.min(sig_off)]);
        assert_eq!(
            &thinned[cd_off + hash_off..cd_off + hash_off + 32],
            expected_page0.as_slice()
        );
    }

    #[test]
    fn strips_embedded_framework_dev_files_while_preserving_runtime_resources() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Lakeside.app");
        let fw = app.join("Frameworks/React.framework");
        fs::create_dir_all(fw.join("Headers/nested")).unwrap();
        fs::create_dir_all(fw.join("PrivateHeaders")).unwrap();
        fs::create_dir_all(fw.join("Modules")).unwrap();
        fs::create_dir_all(fw.join("_CodeSignature")).unwrap();
        fs::create_dir_all(fw.join("Demo.bundle")).unwrap();
        fs::create_dir_all(fw.join("en.lproj")).unwrap();

        let (signed_app, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "Lakeside",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        let (signed_react, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "React",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        fs::write(app.join("Lakeside"), &signed_app).unwrap();
        fs::write(fw.join("React"), &signed_react).unwrap();
        fs::write(fw.join("Info.plist"), b"<plist/>").unwrap();
        fs::write(fw.join("Demo.bundle/data.txt"), b"runtime-asset").unwrap();
        fs::write(fw.join("Assets.car"), b"car-data").unwrap();
        fs::write(fw.join("en.lproj/Localizable.strings"), b"\"ok\"=\"ok\";").unwrap();

        // Build-only artifacts to strip (120 + 80 + 60 + 40 + 50 + 30 + 15 = 395 bytes).
        fs::write(fw.join("Headers/React.h"), vec![b'h'; 120]).unwrap();
        fs::write(fw.join("Headers/nested/Sub.h"), vec![b's'; 80]).unwrap();
        fs::write(fw.join("PrivateHeaders/Priv.h"), vec![b'p'; 60]).unwrap();
        fs::write(fw.join("Modules/module.modulemap"), vec![b'm'; 40]).unwrap();
        fs::write(fw.join("_CodeSignature/CodeResources"), vec![b'c'; 50]).unwrap();
        fs::write(fw.join("._Info.plist"), vec![b'a'; 30]).unwrap();
        fs::write(fw.join("._Headers"), vec![b'd'; 15]).unwrap();

        let report = adhoc_sign_app_bundle(&app, "Lakeside", CPU_TYPE_X86_64).unwrap();
        assert_eq!(report.binaries_checked, 2);
        assert_eq!(report.binaries_signed, 0);
        assert_eq!(report.thinned_binaries, 0);
        assert_eq!(report.stripped_entries, 6);
        assert_eq!(report.bytes_saved, 395);

        assert!(!fw.join("Headers").exists());
        assert!(!fw.join("PrivateHeaders").exists());
        assert!(!fw.join("Modules").exists());
        assert!(!fw.join("_CodeSignature").exists());
        assert!(!fw.join("._Info.plist").exists());
        assert!(!fw.join("._Headers").exists());

        assert!(fw.join("React").is_file());
        assert_eq!(fs::read(fw.join("Info.plist")).unwrap(), b"<plist/>");
        assert_eq!(
            fs::read(fw.join("Demo.bundle/data.txt")).unwrap(),
            b"runtime-asset"
        );
        assert_eq!(fs::read(fw.join("Assets.car")).unwrap(), b"car-data");
        assert!(fw.join("en.lproj/Localizable.strings").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn strip_embedded_framework_dev_files_removes_symlink_without_touching_outside_target() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let outside = dir.path().join("outside_headers");
        fs::create_dir_all(outside.join("Headers")).unwrap();
        fs::write(outside.join("secret.h"), b"keep-outside-secret").unwrap();
        fs::write(outside.join("Headers/keep.h"), b"keep-outside-fw").unwrap();

        let app = dir.path().join("Lakeside.app");
        let react_fw = app.join("Frameworks/React.framework");
        fs::create_dir_all(react_fw.join("PrivateHeaders")).unwrap();
        fs::write(react_fw.join("Info.plist"), b"<plist/>").unwrap();
        fs::write(react_fw.join("PrivateHeaders/priv.h"), vec![b'p'; 25]).unwrap();
        symlink(&outside, react_fw.join("Headers")).unwrap();
        symlink(&outside, react_fw.join("PrivateHeaders/nested_escape")).unwrap();
        symlink(&outside, app.join("Frameworks/Escape.framework")).unwrap();

        let (stripped, bytes) = strip_embedded_framework_dev_files(&app).unwrap();
        assert_eq!(stripped, 2);
        assert_eq!(bytes, 25);
        assert!(fs::symlink_metadata(react_fw.join("Headers")).is_err());
        assert!(fs::symlink_metadata(react_fw.join("PrivateHeaders")).is_err());
        assert!(react_fw.join("Info.plist").is_file());
        assert_eq!(
            fs::read(outside.join("secret.h")).unwrap(),
            b"keep-outside-secret"
        );
        assert_eq!(
            fs::read(outside.join("Headers/keep.h")).unwrap(),
            b"keep-outside-fw"
        );
    }

    #[cfg(unix)]
    #[test]
    fn already_signed_thin_macho_fast_path_preserves_file_and_fixes_non_exec_mode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Lakeside.app");
        let fw = app.join("Frameworks/React.framework");
        fs::create_dir_all(&fw).unwrap();

        let (signed_app, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "Lakeside",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        let (signed_react, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "React",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();

        let app_bin = app.join("Lakeside");
        let react_bin = fw.join("React");
        fs::write(&app_bin, &signed_app).unwrap();
        fs::write(&react_bin, &signed_react).unwrap();
        fs::set_permissions(&app_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&react_bin, fs::Permissions::from_mode(0o644)).unwrap();

        let before_meta = fs::metadata(&app_bin).unwrap();
        let report = adhoc_sign_app_bundle(&app, "Lakeside", CPU_TYPE_X86_64).unwrap();
        assert_eq!(report.binaries_checked, 2);
        assert_eq!(report.binaries_signed, 0);
        assert_eq!(report.thinned_binaries, 0);

        let after_meta = fs::metadata(&app_bin).unwrap();
        assert_eq!(before_meta.ino(), after_meta.ino());
        assert_eq!(
            before_meta.modified().unwrap(),
            after_meta.modified().unwrap()
        );
        assert_eq!(after_meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(&app_bin).unwrap(), signed_app);
        assert_eq!(
            fs::metadata(&react_bin).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read(&react_bin).unwrap(), signed_react);

        let wrong_arch_err = adhoc_sign_app_bundle(&app, "Lakeside", CPU_TYPE_ARM64).unwrap_err();
        assert_eq!(wrong_arch_err.code(), ErrorCode::InvalidManifest);
        assert!(wrong_arch_err.message().contains("architecture mismatch"));
    }

    fn find_codesig_cmd(macho: &[u8]) -> (usize, usize, usize, usize) {
        let ncmds = usize::try_from(read_le_u32(macho, 16).unwrap()).unwrap();
        let sizeofcmds = usize::try_from(read_le_u32(macho, 20).unwrap()).unwrap();
        let mut cur = 32usize;
        for _ in 0..ncmds {
            let cmd = read_le_u32(macho, cur).unwrap();
            let sz = usize::try_from(read_le_u32(macho, cur + 4).unwrap()).unwrap();
            if cmd == LC_CODE_SIGNATURE {
                let off = usize::try_from(read_le_u32(macho, cur + 8).unwrap()).unwrap();
                let len = usize::try_from(read_le_u32(macho, cur + 12).unwrap()).unwrap();
                return (ncmds, sizeofcmds, off, len);
            }
            cur += sz;
        }
        panic!("missing LC_CODE_SIGNATURE");
    }

    fn extract_superblob_slot(macho: &[u8], sig_off: usize, target_slot: u32) -> &[u8] {
        assert_eq!(
            read_be_u32(macho, sig_off).unwrap(),
            CSMAGIC_EMBEDDED_SIGNATURE
        );
        let count = usize::try_from(read_be_u32(macho, sig_off + 8).unwrap()).unwrap();
        let mut offsets = Vec::with_capacity(count);
        for idx in 0..count {
            let base = sig_off + 12 + idx * 8;
            offsets.push((
                read_be_u32(macho, base).unwrap(),
                usize::try_from(read_be_u32(macho, base + 4).unwrap()).unwrap(),
            ));
        }
        let sb_len = usize::try_from(read_be_u32(macho, sig_off + 4).unwrap()).unwrap();
        let pos = offsets.iter().position(|(s, _)| *s == target_slot).unwrap();
        let start = sig_off + offsets[pos].1;
        let end = if pos + 1 < offsets.len() {
            sig_off + offsets[pos + 1].1
        } else {
            sig_off + sb_len
        };
        &macho[start..end]
    }

    fn hex_decode(hex: &str) -> Vec<u8> {
        let (pairs, rem) = hex.as_bytes().as_chunks::<2>();
        assert_eq!(rem, b"");
        pairs
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn build_tightly_packed_bare_signed(cputype: u32, ident: &str) -> Vec<u8> {
        let mut raw = build_synthetic_segment_macho(cputype, false);
        // Place section 0 right after the 3rd load command (32 + 240 = 272) and write code there.
        raw[32 + 72 + 48..32 + 72 + 52].copy_from_slice(&272u32.to_le_bytes());
        let (mut bare, _, _) = adhoc_sign_macho_bytes(&raw, ident, Some(cputype)).unwrap();
        bare[272] = 0x90;
        let (re_signed, was_signed, _) =
            adhoc_sign_macho_bytes(&bare, ident, Some(cputype)).unwrap();
        assert!(!was_signed);
        re_signed
    }

    #[test]
    fn simulator_der_entitlements_blob_matches_reference_encoding() {
        let ent = SimulatorEntitlements::for_bundle_id("com.example.harbour-testapp");
        let der = build_entitlement_blobs(&ent.to_dictionary()).unwrap().der;
        let expected = hex_decode(
            "fade7172000000ac7081a1020101b0819b30400c166170706c69636174696f6e2d6964656e7469666965720c26303030303030303030302e636f6d2e6578616d706c652e686172626f75722d7465737461707030130c0e6765742d7461736b2d616c6c6f770101ff30420c166b6579636861696e2d6163636573732d67726f75707330280c26303030303030303030302e636f6d2e6578616d706c652e686172626f75722d74657374617070",
        );
        assert_eq!(der, expected);
    }

    #[test]
    fn signs_unsigned_macho_with_xml_and_der_simulator_entitlements() {
        let unsigned = build_synthetic_segment_macho(CPU_TYPE_X86_64, false);
        let ent = SimulatorEntitlements::for_bundle_id("com.example.harbour");
        let (signed, was_signed, was_thinned) = adhoc_sign_macho_bytes_with_entitlements(
            &unsigned,
            "com.example.harbour",
            Some(CPU_TYPE_X86_64),
            Some(&ent),
        )
        .unwrap();
        assert!(was_signed && !was_thinned);

        let (_, _, sig_off, _) = find_codesig_cmd(&signed);
        assert_eq!(read_be_u32(&signed, sig_off + 8).unwrap(), 3);
        let cd = extract_superblob_slot(&signed, sig_off, CSSLOT_CODEDIRECTORY);
        let xml_blob = extract_superblob_slot(&signed, sig_off, CSSLOT_ENTITLEMENTS);
        let der_blob = extract_superblob_slot(&signed, sig_off, CSSLOT_DER_ENTITLEMENTS);

        assert_eq!(read_be_u32(cd, 12).unwrap(), CS_ADHOC);
        assert_eq!(read_be_u32(cd, 24).unwrap(), 7);
        let hash_off = usize::try_from(read_be_u32(cd, 16).unwrap()).unwrap();
        let ident_off = usize::try_from(read_be_u32(cd, 20).unwrap()).unwrap();
        assert!(cd[ident_off..].starts_with(b"com.example.harbour\0"));
        assert_eq!(
            &cd[hash_off - 5 * 32..hash_off - 4 * 32],
            Sha256::digest(xml_blob).as_slice()
        );
        assert_eq!(
            &cd[hash_off - 7 * 32..hash_off - 6 * 32],
            Sha256::digest(der_blob).as_slice()
        );
        for empty_slot in [1usize, 2, 3, 4, 6] {
            assert_eq!(
                &cd[hash_off - empty_slot * 32..hash_off - (empty_slot - 1) * 32],
                &[0u8; 32]
            );
        }
        assert_eq!(
            &cd[hash_off..hash_off + 32],
            Sha256::digest(&signed[..CODE_PAGE_SIZE]).as_slice()
        );

        let parsed = plist::Value::from_reader(Cursor::new(&xml_blob[8..])).unwrap();
        let dict = parsed.as_dictionary().unwrap();
        assert_eq!(
            dict["application-identifier"].as_string(),
            Some("0000000000.com.example.harbour")
        );
        assert_eq!(dict["get-task-allow"].as_boolean(), Some(true));
        assert_eq!(
            dict["keychain-access-groups"].as_array().unwrap()[0].as_string(),
            Some("0000000000.com.example.harbour")
        );

        let (second, second_signed, _) = adhoc_sign_macho_bytes_with_entitlements(
            &signed,
            "com.example.harbour",
            Some(CPU_TYPE_X86_64),
            Some(&ent),
        )
        .unwrap();
        assert!(!second_signed);
        assert_eq!(second, signed);
    }

    #[test]
    fn replaces_existing_bare_signature_with_entitlements_without_header_padding() {
        let bare = build_tightly_packed_bare_signed(CPU_TYPE_X86_64, "Harbour");
        let (orig_ncmds, orig_sizeofcmds, orig_sig_off, _) = find_codesig_cmd(&bare);
        let ent = SimulatorEntitlements::for_bundle_id("com.example.harbour-testapp");
        let (upgraded, was_signed, _) = adhoc_sign_macho_bytes_with_entitlements(
            &bare,
            "com.example.harbour-testapp",
            Some(CPU_TYPE_X86_64),
            Some(&ent),
        )
        .unwrap();
        assert!(was_signed);
        assert_eq!(upgraded[272], 0x90);
        let (new_ncmds, new_sizeofcmds, new_sig_off, new_sig_len) = find_codesig_cmd(&upgraded);
        assert_eq!(new_ncmds, orig_ncmds);
        assert_eq!(new_sizeofcmds, orig_sizeofcmds);
        assert_eq!(new_sig_off, orig_sig_off);
        assert_eq!(new_sig_off + new_sig_len, upgraded.len());
        let le_filesize = read_le_u64(&upgraded, 32 + 152 + 48).unwrap();
        assert_eq!(le_filesize, u64::try_from(upgraded.len() - 4096).unwrap());
        let cd = extract_superblob_slot(&upgraded, new_sig_off, CSSLOT_CODEDIRECTORY);
        let hash_off = usize::try_from(read_be_u32(cd, 16).unwrap()).unwrap();
        assert_eq!(
            &cd[hash_off..hash_off + 32],
            Sha256::digest(&upgraded[..CODE_PAGE_SIZE]).as_slice()
        );
        let (changed_id, changed_signed, _) = adhoc_sign_macho_bytes_with_entitlements(
            &upgraded,
            "com.other.bundle",
            Some(CPU_TYPE_X86_64),
            Some(&SimulatorEntitlements::for_bundle_id("com.other.bundle")),
        )
        .unwrap();
        assert!(changed_signed);
        assert_ne!(changed_id, upgraded);
    }

    #[test]
    fn app_bundle_signs_main_executable_with_entitlements_from_xml_or_binary_plist() {
        for binary_plist in [false, true] {
            let dir = TempDir::new().unwrap();
            let app = dir.path().join("Harbour.app");
            let fw = app.join("Frameworks/React.framework");
            fs::create_dir_all(&fw).unwrap();
            let bare_app = build_tightly_packed_bare_signed(CPU_TYPE_X86_64, "Harbour");
            let bare_fw = build_tightly_packed_bare_signed(CPU_TYPE_X86_64, "React");
            fs::write(app.join("Harbour"), &bare_app).unwrap();
            fs::write(fw.join("React"), &bare_fw).unwrap();

            let mut dict = plist::Dictionary::new();
            dict.insert(
                "CFBundleIdentifier".to_owned(),
                plist::Value::String("com.example.harbour-testapp".to_owned()),
            );
            let val = plist::Value::Dictionary(dict);
            let plist_bytes = if binary_plist {
                crate::plist_util::encode_binary_plist(&val).unwrap()
            } else {
                encode_xml_plist(&val).unwrap()
            };
            fs::write(app.join("Info.plist"), plist_bytes).unwrap();

            let first = adhoc_sign_app_bundle(&app, "Harbour", CPU_TYPE_X86_64).unwrap();
            assert_eq!(first.binaries_checked, 2);
            assert_eq!(first.binaries_signed, 1);

            let main_bytes = fs::read(app.join("Harbour")).unwrap();
            let (_, _, sig_off, _) = find_codesig_cmd(&main_bytes);
            assert_eq!(read_be_u32(&main_bytes, sig_off + 8).unwrap(), 3);
            let _ = extract_superblob_slot(&main_bytes, sig_off, CSSLOT_ENTITLEMENTS);
            let _ = extract_superblob_slot(&main_bytes, sig_off, CSSLOT_DER_ENTITLEMENTS);
            assert_eq!(fs::read(fw.join("React")).unwrap(), bare_fw);

            let second = adhoc_sign_app_bundle(&app, "Harbour", CPU_TYPE_X86_64).unwrap();
            assert_eq!(second.binaries_signed, 0);
        }
    }

    #[test]
    fn negative_space_rejects_invalid_ident_and_corrupt_existing_codesig() {
        let bare = build_tightly_packed_bare_signed(CPU_TYPE_X86_64, "Harbour");
        let ent = SimulatorEntitlements::for_bundle_id("com.example.&<>");
        assert_eq!(
            adhoc_sign_macho_bytes(&bare, "", Some(CPU_TYPE_X86_64))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            adhoc_sign_macho_bytes(&bare, "bad\0id", Some(CPU_TYPE_X86_64))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );

        let mut trailing_junk = bare.clone();
        trailing_junk.push(0x42);
        assert_eq!(
            adhoc_sign_macho_bytes_with_entitlements(
                &trailing_junk,
                "com.example",
                Some(CPU_TYPE_X86_64),
                Some(&ent)
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidManifest
        );

        let mut bad_offset = bare;
        let cmd_off = 32 + 152 + 72;
        bad_offset[cmd_off + 8..cmd_off + 12].copy_from_slice(&4000u32.to_le_bytes());
        assert_eq!(
            adhoc_sign_macho_bytes_with_entitlements(
                &bad_offset,
                "com.example",
                Some(CPU_TYPE_X86_64),
                Some(&ent)
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidManifest
        );

        // XML special characters in bundle ID round-trip safely through XML & DER slots.
        let unsigned = build_synthetic_segment_macho(CPU_TYPE_X86_64, false);
        let (escaped, ok, _) = adhoc_sign_macho_bytes_with_entitlements(
            &unsigned,
            "com.example.&<>",
            Some(CPU_TYPE_X86_64),
            Some(&ent),
        )
        .unwrap();
        assert!(ok);
        let (_, _, sig_off, _) = find_codesig_cmd(&escaped);
        let xml_blob = extract_superblob_slot(&escaped, sig_off, CSSLOT_ENTITLEMENTS);
        let parsed = plist::Value::from_reader(Cursor::new(&xml_blob[8..])).unwrap();
        assert_eq!(
            parsed.as_dictionary().unwrap()["application-identifier"].as_string(),
            Some("0000000000.com.example.&<>")
        );
    }

    #[cfg(unix)]
    #[test]
    fn entitlement_signed_bundle_fast_path_preserves_inode_and_fixes_mode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Harbour.app");
        fs::create_dir_all(&app).unwrap();
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "CFBundleIdentifier".to_owned(),
            plist::Value::String("com.example.harbour-testapp".to_owned()),
        );
        fs::write(
            app.join("Info.plist"),
            encode_xml_plist(&plist::Value::Dictionary(dict)).unwrap(),
        )
        .unwrap();
        let bare_app = build_tightly_packed_bare_signed(CPU_TYPE_X86_64, "Harbour");
        let app_bin = app.join("Harbour");
        fs::write(&app_bin, &bare_app).unwrap();

        let first = adhoc_sign_app_bundle(&app, "Harbour", CPU_TYPE_X86_64).unwrap();
        assert_eq!(first.binaries_signed, 1);

        fs::set_permissions(&app_bin, fs::Permissions::from_mode(0o644)).unwrap();
        let before = fs::metadata(&app_bin).unwrap();
        let second = adhoc_sign_app_bundle(&app, "Harbour", CPU_TYPE_X86_64).unwrap();
        assert_eq!(second.binaries_signed, 0);
        let after = fs::metadata(&app_bin).unwrap();
        assert_eq!(before.ino(), after.ino());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert_eq!(after.permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn app_bundle_signs_extension_executables_and_their_frameworks() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        let appex = app.join("PlugIns/Widgets.appex");
        let framework = appex.join("Frameworks/Own.framework");
        fs::create_dir_all(framework.join("Headers")).unwrap();
        let unsigned = build_synthetic_segment_macho(CPU_TYPE_X86_64, false);
        for path in [
            app.join("Demo"),
            appex.join("Widgets"),
            framework.join("Own"),
        ] {
            fs::write(path, &unsigned).unwrap();
        }
        fs::write(
            appex.join("Info.plist"),
            "<plist version=\"1.0\"><dict>\
             <key>CFBundleExecutable</key><string>Widgets</string>\
             <key>CFBundleIdentifier</key><string>dev.demo.app.widgets</string>\
             </dict></plist>",
        )
        .unwrap();

        let report = adhoc_sign_app_bundle(&app, "Demo", CPU_TYPE_X86_64).unwrap();
        assert_eq!((report.binaries_checked, report.binaries_signed), (3, 3));
        assert!(!framework.join("Headers").exists());

        let signed = fs::read(appex.join("Widgets")).unwrap();
        let (_, _, sig_off, _) = find_codesig_cmd(&signed);
        let xml = extract_superblob_slot(&signed, sig_off, CSSLOT_ENTITLEMENTS);
        assert!(String::from_utf8_lossy(xml).contains("0000000000.dev.demo.app.widgets"));
        assert!(
            is_already_signed_as(
                &appex.join("Widgets"),
                "dev.demo.app.widgets",
                Some(CPU_TYPE_X86_64),
                true,
                None
            )
            .unwrap()
        );
        assert!(is_already_signed_thin_macho(&framework.join("Own"), None).unwrap());

        let again = adhoc_sign_app_bundle(&app, "Demo", CPU_TYPE_X86_64).unwrap();
        assert_eq!(again.binaries_signed, 0);

        fs::remove_file(appex.join("Widgets")).unwrap();
        assert!(adhoc_sign_app_bundle(&app, "Demo", CPU_TYPE_X86_64).is_err());
    }

    #[test]
    fn programs_with_linked_entitlements_get_a_signature_without_any() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        let appex = app.join("PlugIns/Widgets.appex");
        fs::create_dir_all(&appex).unwrap();
        let mut program = build_synthetic_segment_macho(CPU_TYPE_X86_64, false);
        // The one section of `__TEXT`, after the Mach-O header and the segment command.
        let section = 32 + 72;
        program[section..section + 14].copy_from_slice(b"__entitlements");
        program[section + 40..section + 48].copy_from_slice(&8u64.to_le_bytes());
        let (program, _, _) = adhoc_sign_macho_bytes(&program, "Linked", None).unwrap();
        for (bundle, name, id) in [
            (&app, "Demo", "dev.demo.app"),
            (&appex, "Widgets", "dev.demo.app.widgets"),
        ] {
            fs::write(bundle.join(name), &program).unwrap();
            fs::write(
                bundle.join("Info.plist"),
                format!(
                    "<plist version=\"1.0\"><dict><key>CFBundleExecutable</key>\
                     <string>{name}</string><key>CFBundleIdentifier</key><string>{id}</string>\
                     </dict></plist>"
                ),
            )
            .unwrap();
        }

        let report = adhoc_sign_app_bundle(&app, "Demo", CPU_TYPE_X86_64).unwrap();
        assert_eq!((report.binaries_checked, report.binaries_signed), (2, 2));
        for (path, id) in [
            (app.join("Demo"), "dev.demo.app"),
            (appex.join("Widgets"), "dev.demo.app.widgets"),
        ] {
            assert!(has_entitlements_section(&path, None).unwrap());
            let signed = fs::read(&path).unwrap();
            let signature = read_adhoc_signature(&signed).unwrap();
            assert_eq!(signature.identifier, id);
            assert!(signature.blobs.xml_entitlements.is_none());
            assert!(signature.blobs.der_entitlements.is_none());
            assert!(!signature.blobs.is_linker_signed);
            let bundle = path.parent().unwrap();
            let digest = |name: &str| Sha256::digest(fs::read(bundle.join(name)).unwrap());
            let seal = signature.blobs.seal.unwrap();
            assert_eq!(seal.info_plist, digest("Info.plist").as_slice());
            assert_eq!(
                seal.resources,
                digest("_CodeSignature/CodeResources").as_slice()
            );
            assert_eq!(restore_adhoc_signature(&signed, &signed).unwrap(), signed);
        }
        let sign_again = || {
            adhoc_sign_app_bundle(&app, "Demo", CPU_TYPE_X86_64)
                .unwrap()
                .binaries_signed
        };
        assert_eq!(sign_again(), 0);
        fs::write(app.join("main.jsbundle"), "new").unwrap();
        assert_eq!(sign_again(), 1);
        // The app's list holds the extension's files too.
        fs::write(appex.join("Assets.car"), "new").unwrap();
        assert_eq!(sign_again(), 2);
        assert_eq!(sign_again(), 0);
    }

    #[test]
    fn a_program_that_already_holds_entitlements_in_its_signature_loses_them_once_linked() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("Demo");
        let entitlements = SimulatorEntitlements::for_bundle_id("dev.demo.app");
        fs::write(&path, build_synthetic_segment_macho(CPU_TYPE_ARM64, false)).unwrap();
        embed_entitlements(&path, "dev.demo.app", &entitlements.to_xml_plist().unwrap()).unwrap();
        assert!(!is_already_signed_as(&path, "dev.demo.app", None, false, None).unwrap());

        let seal = BundleSeal {
            info_plist: [1; 32],
            resources: [3; 32],
        };
        let content = SignatureContent::Bundle(seal, None);
        let (signed, _, _) =
            ensure_file_adhoc_signed(&path, "dev.demo.app", None, content).unwrap();
        assert!(signed);
        let is_sealed =
            |seal| is_already_signed_as(&path, "dev.demo.app", None, false, Some(seal)).unwrap();
        assert!(is_sealed(seal));
        assert!(!is_sealed(BundleSeal {
            resources: [4; 32],
            ..seal
        }));
        assert!(is_already_signed_as(&path, "dev.demo.app", None, false, None).unwrap());
        assert!(!is_already_signed_as(&path, "dev.demo.app", None, true, None).unwrap());
        assert!(!is_already_signed_as(&path, "dev.demo.other", None, false, None).unwrap());
    }

    #[test]
    fn embeds_arbitrary_entitlements_in_both_signature_forms() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("Demo");
        fs::write(&path, build_synthetic_segment_macho(CPU_TYPE_ARM64, false)).unwrap();
        let plist = |body: &str| format!("<plist version=\"1.0\">{body}</plist>").into_bytes();
        let entitlements = plist(
            "<dict><key>z</key><array><string>group.a</string></array>\
             <key>n</key><integer>-129</integer><key>b</key><integer>128</integer>\
             <key>a</key><dict><key>x</key><true/></dict></dict>",
        );
        embed_entitlements(&path, "dev.demo.app", &entitlements).unwrap();

        let signed = fs::read(&path).unwrap();
        let (_, _, sig_off, _) = find_codesig_cmd(&signed);
        let xml = extract_superblob_slot(&signed, sig_off, CSSLOT_ENTITLEMENTS);
        assert_eq!(
            plist::Value::from_reader(Cursor::new(&xml[8..])).unwrap(),
            plist::Value::from_reader(Cursor::new(&entitlements)).unwrap()
        );
        let der = extract_superblob_slot(&signed, sig_off, CSSLOT_DER_ENTITLEMENTS);
        let expected = [
            b"\x70\x36\x02\x01\x01\xb0\x31".as_slice(),
            b"\x30\x0d\x0c\x01a\xb0\x08\x30\x06\x0c\x01x\x01\x01\xff",
            b"\x30\x07\x0c\x01b\x02\x02\x00\x80",
            b"\x30\x07\x0c\x01n\x02\x02\xff\x7f",
            b"\x30\x0e\x0c\x01z\x30\x09\x0c\x07group.a",
        ]
        .concat();
        assert_eq!(&der[8..], expected);
        assert!(is_already_signed_as(&path, "dev.demo.app", None, true, None).unwrap());

        embed_entitlements(&path, "dev.demo.app", &entitlements).unwrap();
        assert_eq!(fs::read(&path).unwrap(), signed);
        let deep = "<array>".repeat(20) + &"</array>".repeat(20);
        for invalid in [
            "<array/>".to_owned(),
            "<dict><key>d</key><data>AA==</data></dict>".to_owned(),
            format!("<dict><key>d</key>{deep}</dict>"),
        ] {
            assert!(embed_entitlements(&path, "dev.demo.app", &plist(&invalid)).is_err());
        }
        assert_eq!(fs::read(&path).unwrap(), signed);
    }

    #[test]
    fn restores_the_identifier_and_entitlements_of_an_adhoc_signature() {
        let unsigned = build_synthetic_segment_macho(CPU_TYPE_ARM64, false);
        let entitlements = SimulatorEntitlements::for_bundle_id("dev.demo.app");
        let sign = |ident, entitlements| {
            adhoc_sign_macho_bytes_with_entitlements(&unsigned, ident, None, entitlements)
                .unwrap()
                .0
        };
        let original = sign("dev.demo.app", Some(&entitlements));
        // What `llvm-objcopy` leaves behind: a bare signature under another name.
        let rewritten = sign("stripped", None);
        assert_ne!(original, rewritten);
        assert!(has_restorable_adhoc_signature(&original));
        assert_eq!(
            restore_adhoc_signature(&original, &rewritten).unwrap(),
            original
        );
        assert_eq!(
            restore_adhoc_signature(&rewritten, &original).unwrap(),
            rewritten
        );

        assert!(!has_restorable_adhoc_signature(&unsigned));
        let foreign = build_synthetic_segment_macho(CPU_TYPE_ARM64, true);
        assert!(!has_restorable_adhoc_signature(&foreign));
        assert!(restore_adhoc_signature(&foreign, &rewritten).is_err());
        let mut certified = original;
        let (_, _, sig_off, _) = find_codesig_cmd(&certified);
        let directory = usize::try_from(read_be_u32(&certified, sig_off + 16).unwrap()).unwrap();
        certified[sig_off + directory + 15] &= !2;
        assert!(!has_restorable_adhoc_signature(&certified));
    }

    #[test]
    fn reads_app_group_entitlements_from_thin_macho_without_loading_full_binary() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("App");
        let unsigned = build_synthetic_segment_macho(CPU_TYPE_ARM64, false);
        fs::write(&path, &unsigned).unwrap();
        assert_eq!(
            read_app_group_entitlements(&path).unwrap(),
            Vec::<String>::new()
        );

        let no_groups =
            br#"<plist version="1.0"><dict><key>get-task-allow</key><true/></dict></plist>"#;
        embed_entitlements(&path, "com.otalog.app", no_groups).unwrap();
        assert_eq!(
            read_app_group_entitlements(&path).unwrap(),
            Vec::<String>::new()
        );

        let with_groups = br#"<plist version="1.0"><dict><key>com.apple.security.application-groups</key><array><string>group.com.otalog.app</string><string>group.com.otalog.app</string><string></string></array></dict></plist>"#;
        embed_entitlements(&path, "com.otalog.app", with_groups).unwrap();
        assert_eq!(
            read_app_group_entitlements(&path).unwrap(),
            vec!["group.com.otalog.app"]
        );
    }
}
