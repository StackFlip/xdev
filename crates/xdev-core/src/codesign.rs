//! Clean-room pure-Rust Mach-O 64-bit ad-hoc `LC_CODE_SIGNATURE` signer.
//!
//! Ensures simulator `.app` executables and embedded frameworks/dylibs carry valid
//! linker-style ad-hoc code signatures (`CS_ADHOC | CS_LINKER_SIGNED`, SHA-256 page digests,
//! 112-byte fixed `CS_CodeDirectory` header) matching the target architecture without external tools.

use std::fs::{self, DirEntry, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{ErrorCode, XdevError};
use crate::macho::{CPU_TYPE_ARM64, CPU_TYPE_X86_64, inspect_macho_file_for_cputype};

const MH_MAGIC_64: u32 = 0xfeed_facf;
const MH_EXECUTE: u32 = 0x0000_0002;
const FAT_MAGIC_BE: u32 = 0xcafe_babe;
const FAT_ARCHS_MAX: usize = 32;

const LC_SEGMENT_64: u32 = 0x0000_0019;
const LC_CODE_SIGNATURE: u32 = 0x0000_001d;

const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CD_VERSION_EXEC_SEG: u32 = 0x0002_0400;
const CS_ADHOC_LINKER_SIGNED: u32 = 0x0002_0002;
const CD_FIXED_HEADER_LEN: usize = 112;
const CD_FIXED_HEADER_LEN_U32: u32 = 112;
const SUPERBLOB_HEADER_LEN: usize = 20;
const CODE_PAGE_SIZE: usize = 4096;
const CODE_PAGE_SHIFT: u8 = 12;
const STRIP_WALK_ENTRIES_MAX: usize = 250_000;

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
struct ThinLayout {
    filetype: u32,
    ncmds: u32,
    sizeofcmds: u32,
    has_code_signature: bool,
    text_range: Option<(u64, u64)>,
    linkedit: Option<LinkeditLoc>,
    min_section_off: usize,
}

/// Ensures every Mach-O executable and embedded framework/dylib in `app_bundle_dir` has an
/// ad-hoc `LC_CODE_SIGNATURE` for `target_cputype` and executable `0o755` permissions on Unix.
///
/// Only mutates files strictly inside `app_bundle_dir`. Strips build-only framework artifacts via
/// [`strip_embedded_framework_dev_files`], thins all universal fat binaries to the single
/// `target_cputype` slice in place, and ad-hoc signs any slice lacking `LC_CODE_SIGNATURE`.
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

    let mut targets = vec![(executable_name.to_owned(), main_bin)];
    let frameworks_dir = app_bundle_dir.join("Frameworks");
    if frameworks_dir.is_dir() {
        collect_bundle_frameworks(&frameworks_dir, &mut targets)?;
    }

    let mut report = AdhocSignReport {
        stripped_entries,
        bytes_saved: stripped_bytes,
        ..AdhocSignReport::default()
    };
    for (ident, path) in &targets {
        assert_inside_bundle(&canonical_bundle, path)?;
        let (signed, thinned, saved) = ensure_file_adhoc_signed(path, ident, Some(target_cputype))?;
        report.binaries_checked = report.binaries_checked.saturating_add(1);
        if signed {
            report.binaries_signed = report.binaries_signed.saturating_add(1);
        }
        if thinned {
            report.thinned_binaries = report.thinned_binaries.saturating_add(1);
        }
        report.bytes_saved = report.bytes_saved.saturating_add(saved);
    }
    Ok(report)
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
/// Returns [`XdevError`] when `bytes` is not a valid 64-bit Mach-O / fat archive, lacks the
/// requested `target_cputype`, has no `__LINKEDIT` segment, or lacks header command padding.
pub fn adhoc_sign_macho_bytes(
    bytes: &[u8],
    identifier: &str,
    target_cputype: Option<u32>,
) -> Result<(Vec<u8>, bool, bool), XdevError> {
    if read_be_u32(bytes, 0).ok() == Some(FAT_MAGIC_BE) {
        let slice = extract_fat_slice(bytes, target_cputype)?;
        let layout = scan_thin_macho(slice, target_cputype)?;
        if layout.has_code_signature {
            return Ok((slice.to_vec(), false, true));
        }
        let signed = append_adhoc_signature(slice, &layout, identifier)?;
        return Ok((signed, true, true));
    }

    let layout = scan_thin_macho(bytes, target_cputype)?;
    if layout.has_code_signature {
        return Ok((bytes.to_vec(), false, false));
    }
    let signed = append_adhoc_signature(bytes, &layout, identifier)?;
    Ok((signed, true, false))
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

fn ensure_file_adhoc_signed(
    path: &Path,
    identifier: &str,
    target_cputype: Option<u32>,
) -> Result<(bool, bool, u64), XdevError> {
    if is_already_signed_thin_macho(path, target_cputype)? {
        ensure_executable_mode(path)?;
        return Ok((false, false, 0));
    }
    let raw = fs::read(path).map_err(|err| XdevError::io(path, &err))?;
    let (updated, signed, thinned) = adhoc_sign_macho_bytes(&raw, identifier, target_cputype)?;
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

fn write_atomic_executable(path: &Path, bytes: &[u8]) -> Result<(), XdevError> {
    let tmp_path = path.with_extension("codesign.tmp");
    {
        let mut file = File::create(&tmp_path).map_err(|err| XdevError::io(&tmp_path, &err))?;
        file.write_all(bytes)
            .map_err(|err| XdevError::io(&tmp_path, &err))?;
    }
    ensure_executable_mode(&tmp_path)?;
    fs::rename(&tmp_path, path).map_err(|err| XdevError::io(path, &err))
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

fn scan_thin_macho(bytes: &[u8], expected_cputype: Option<u32>) -> Result<ThinLayout, XdevError> {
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
        has_code_signature: false,
        text_range: None,
        linkedit: None,
        min_section_off: bytes.len(),
    };
    scan_load_commands(bytes, ncmds, cmds_end, &mut layout)?;
    Ok(layout)
}

fn scan_load_commands(
    bytes: &[u8],
    ncmds: u32,
    cmds_end: usize,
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
        if cmd == LC_CODE_SIGNATURE && cmdsize >= 16 && read_le_u32(bytes, cursor + 12)? > 0 {
            layout.has_code_signature = true;
        } else if cmd == LC_SEGMENT_64 && cmdsize >= 72 {
            scan_segment_64(bytes, cursor, cmdsize, layout)?;
        }
        cursor = cursor.saturating_add(cmdsize);
    }
    Ok(())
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

fn append_adhoc_signature(
    bytes: &[u8],
    layout: &ThinLayout,
    identifier: &str,
) -> Result<Vec<u8>, XdevError> {
    let linkedit = layout.linkedit.ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("Mach-O missing __LINKEDIT segment for {identifier}"),
        )
    })?;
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
    let n_code_slots = sig_offset.div_ceil(CODE_PAGE_SIZE);
    let ident_len = identifier.len().saturating_add(1);
    let hash_offset = CD_FIXED_HEADER_LEN.saturating_add(ident_len);
    let cd_len = hash_offset.saturating_add(n_code_slots.saturating_mul(32));
    let superblob_len = SUPERBLOB_HEADER_LEN.saturating_add(cd_len);

    let sig_off_u32 = u32::try_from(sig_offset)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "Mach-O binary exceeds 4 GiB"))?;
    let sig_size_u32 = u32::try_from(superblob_len)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "CodeDirectory exceeds 4 GiB"))?;

    let mut out = Vec::with_capacity(sig_offset.saturating_add(superblob_len));
    out.extend_from_slice(bytes);
    out.resize(sig_offset, 0);

    // Patch Mach-O header, LC_CODE_SIGNATURE, and __LINKEDIT before hashing code pages.
    patch_header_for_codesign(
        &mut out,
        layout,
        cmds_end,
        linkedit,
        sig_off_u32,
        sig_size_u32,
    )?;
    let cd_blob = build_code_directory(&out, layout, identifier, sig_offset, cd_len)?;
    write_superblob(&mut out, superblob_len, &cd_blob)?;
    Ok(out)
}

fn patch_header_for_codesign(
    out: &mut [u8],
    layout: &ThinLayout,
    cmds_end: usize,
    linkedit: LinkeditLoc,
    sig_off_u32: u32,
    sig_size_u32: u32,
) -> Result<(), XdevError> {
    let new_ncmds = layout.ncmds.saturating_add(1);
    let new_sizeofcmds = layout.sizeofcmds.saturating_add(16);
    write_le_u32(out, 16, new_ncmds)?;
    write_le_u32(out, 20, new_sizeofcmds)?;

    write_le_u32(out, cmds_end, LC_CODE_SIGNATURE)?;
    write_le_u32(out, cmds_end + 4, 16)?;
    write_le_u32(out, cmds_end + 8, sig_off_u32)?;
    write_le_u32(out, cmds_end + 12, sig_size_u32)?;

    let new_end = u64::from(sig_off_u32).saturating_add(u64::from(sig_size_u32));
    let new_filesize = new_end.saturating_sub(linkedit.fileoff);
    let aligned_vmsize = align_up_u64(new_filesize, CODE_PAGE_SIZE as u64);
    let new_vmsize = linkedit.vmsize.max(aligned_vmsize);
    write_le_u64(out, linkedit.cmd_offset + 32, new_vmsize)?;
    write_le_u64(out, linkedit.cmd_offset + 48, new_filesize)?;
    Ok(())
}

fn build_code_directory(
    code_bytes: &[u8],
    layout: &ThinLayout,
    identifier: &str,
    sig_offset: usize,
    cd_len: usize,
) -> Result<Vec<u8>, XdevError> {
    let cd_len_u32 = u32::try_from(cd_len)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "CodeDirectory exceeds 4 GiB"))?;
    let ident_len = identifier.len().saturating_add(1);
    let hash_offset = u32::try_from(CD_FIXED_HEADER_LEN.saturating_add(ident_len))
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "identifier exceeds 4 GiB"))?;
    let n_code_slots = u32::try_from(sig_offset.div_ceil(CODE_PAGE_SIZE))
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "page slot count exceeds u32"))?;
    let (exec_base, exec_limit) = layout.text_range.unwrap_or((0, 0));
    let exec_flags: u64 = u64::from(layout.filetype == MH_EXECUTE);

    let mut cd = Vec::with_capacity(cd_len);
    cd.extend_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
    cd.extend_from_slice(&cd_len_u32.to_be_bytes());
    cd.extend_from_slice(&CD_VERSION_EXEC_SEG.to_be_bytes());
    cd.extend_from_slice(&CS_ADHOC_LINKER_SIGNED.to_be_bytes());
    cd.extend_from_slice(&hash_offset.to_be_bytes());
    cd.extend_from_slice(&CD_FIXED_HEADER_LEN_U32.to_be_bytes());
    cd.extend_from_slice(&0u32.to_be_bytes()); // nSpecialSlots
    cd.extend_from_slice(&n_code_slots.to_be_bytes());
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

    cd.extend_from_slice(identifier.as_bytes());
    cd.push(0);

    for chunk in code_bytes.chunks(CODE_PAGE_SIZE) {
        let digest = Sha256::digest(chunk);
        cd.extend_from_slice(&digest);
    }
    Ok(cd)
}

fn write_superblob(
    out: &mut Vec<u8>,
    superblob_len: usize,
    cd_blob: &[u8],
) -> Result<(), XdevError> {
    let sb_len_u32 = u32::try_from(superblob_len)
        .map_err(|_| XdevError::new(ErrorCode::ManifestTooLarge, "SuperBlob exceeds 4 GiB"))?;
    out.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
    out.extend_from_slice(&sb_len_u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes()); // count
    out.extend_from_slice(&0u32.to_be_bytes()); // CSSLOT_CODEDIRECTORY
    out.extend_from_slice(&20u32.to_be_bytes()); // offset of cd_blob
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
            adhoc_sign_macho_bytes(&unsigned, "MusicApp", Some(CPU_TYPE_X86_64)).unwrap();
        assert!(was_signed);
        assert!(!was_thinned);

        let bin_path = dir.path().join("MusicApp");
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
            adhoc_sign_macho_bytes(&signed, "MusicApp", Some(CPU_TYPE_X86_64)).unwrap();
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
        let app = dir.path().join("MusicApp.app");
        let fws = app.join("Frameworks/hermesvm.framework");
        fs::create_dir_all(&fws).unwrap();

        fs::write(
            app.join("MusicApp"),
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

        let report = adhoc_sign_app_bundle(&app, "MusicApp", CPU_TYPE_X86_64).unwrap();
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
        let app = dir.path().join("MusicApp.app");
        let fws = app.join("Frameworks/React.framework");
        fs::create_dir_all(&fws).unwrap();

        let (signed_app, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "MusicApp",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        fs::write(app.join("MusicApp"), &signed_app).unwrap();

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

        let report = adhoc_sign_app_bundle(&app, "MusicApp", CPU_TYPE_X86_64).unwrap();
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
        let app = dir.path().join("MusicApp.app");
        let fw = app.join("Frameworks/React.framework");
        fs::create_dir_all(fw.join("Headers/nested")).unwrap();
        fs::create_dir_all(fw.join("PrivateHeaders")).unwrap();
        fs::create_dir_all(fw.join("Modules")).unwrap();
        fs::create_dir_all(fw.join("_CodeSignature")).unwrap();
        fs::create_dir_all(fw.join("Demo.bundle")).unwrap();
        fs::create_dir_all(fw.join("en.lproj")).unwrap();

        let (signed_app, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "MusicApp",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        let (signed_react, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "React",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        fs::write(app.join("MusicApp"), &signed_app).unwrap();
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

        let report = adhoc_sign_app_bundle(&app, "MusicApp", CPU_TYPE_X86_64).unwrap();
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

        let app = dir.path().join("MusicApp.app");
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
        let app = dir.path().join("MusicApp.app");
        let fw = app.join("Frameworks/React.framework");
        fs::create_dir_all(&fw).unwrap();

        let (signed_app, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "MusicApp",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();
        let (signed_react, _, _) = adhoc_sign_macho_bytes(
            &build_synthetic_segment_macho(CPU_TYPE_X86_64, false),
            "React",
            Some(CPU_TYPE_X86_64),
        )
        .unwrap();

        let app_bin = app.join("MusicApp");
        let react_bin = fw.join("React");
        fs::write(&app_bin, &signed_app).unwrap();
        fs::write(&react_bin, &signed_react).unwrap();
        fs::set_permissions(&app_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&react_bin, fs::Permissions::from_mode(0o644)).unwrap();

        let before_meta = fs::metadata(&app_bin).unwrap();
        let report = adhoc_sign_app_bundle(&app, "MusicApp", CPU_TYPE_X86_64).unwrap();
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

        let wrong_arch_err = adhoc_sign_app_bundle(&app, "MusicApp", CPU_TYPE_ARM64).unwrap_err();
        assert_eq!(wrong_arch_err.code(), ErrorCode::InvalidManifest);
        assert!(wrong_arch_err.message().contains("architecture mismatch"));
    }
}
