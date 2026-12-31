//! Isolated Linux shims and dispatchers for Darwin build tools (`actool`, `ibtool`, `momc`, `xcstringstool`).
//!
//! Materializes tiny POSIX wrappers strictly inside `<build_root>/shims/darwin-tools/`, links
//! an isolated `<build_root>/shims/darwin-overlay/` platform tree for `SwiftBuild`
//! (`XCODE_EXTRA_PLATFORM_FOLDERS`) without mutating the read-only Darwin SDK, and configures
//! `swift` / `swift-build` wrappers when needed without touching `node_modules/`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};

use xdev_core::actool::run_actool;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::ibtool::run_ibtool;
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::xcstrings::run_xcstringstool;

use crate::build_common::prepend_swift_path;
use crate::nitro_ui::{
    SvgRasterizer, find_svg_rasterizer, rasterize_svg_to_png, shell_single_quote,
    write_executable_shim,
};
use crate::swift_sdk_compat::{SdkSwiftCompatInfo, probe_darwin_sdk_compat_cached};
use crate::toolchain::{EnvSnapshot, find_executable_in_env};

const DARWIN_TOOLS_SHIM_SUBDIR: &str = "darwin-tools";
const DARWIN_OVERLAY_SHIM_SUBDIR: &str = "darwin-overlay";
const SWIFT_WRAPPER_SHIM_SUBDIR: &str = "swift";
const DARWIN_BUILD_TOOLS: [&str; 4] = ["actool", "ibtool", "xcstringstool", "momc"];
const MAX_PLATFORMS: usize = 32;
const WARNED_IMAGES_MAX: usize = 5;
const MAX_SDK_DIR_ENTRIES: usize = 256;
const MAX_PLATFORM_PLIST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LIBCXX_SHIM_BYTES: u64 = 256 * 1024;
const SWIFT_FUNCTION_WRAPPER_MARKER: &[u8] = b"__SwiftFunctionWrapper";

/// Configuration for building an isolated `PATH` and optional `swift` / `swift-build` wrappers.
#[derive(Debug, Clone, Copy)]
pub struct SwiftToolPathOptions<'a> {
    /// Host `swift` driver executable path.
    pub swift_bin: &'a Path,
    /// Caller's baseline `PATH` string.
    pub existing_path: &'a str,
    /// Running `xdev` executable path used to materialize `actool` / `ibtool` / `xcstringstool`.
    pub xdev_exe: Option<&'a Path>,
    /// Root directory of `darwin.artifactbundle` for the isolated `Developer/Platforms` overlay.
    pub darwin_sdk_root: Option<&'a Path>,
    /// Optional Swift C++ interop include directory injected during `swift build`.
    pub swift_cpp_include: Option<&'a Path>,
    /// Optional include directory providing `__OBJC__`-guarded `*-Swift.h` shims via `-Xcc -I`.
    pub swift_objc_guard_dir: Option<&'a Path>,
    /// Subdirectory under `<build_root>/shims/` storing the `swift` and `swift-build` wrappers.
    pub wrapper_subdir: &'a str,
    /// Optional XDG `xdev` cache directory (`resolve_cache_base`) for caching SDK compat probes.
    pub cache_base: Option<&'a Path>,
}

/// Materializes `actool`, `ibtool`, and `xcstringstool` shims inside
/// `<build_root>/shims/darwin-tools/` invoking `xdev __darwin-tool <tool>`, returning the
/// created shim directory path.
///
/// # Errors
///
/// Returns [`XdevError`] if opening the shim directory or writing executable scripts fails.
pub fn prepare_darwin_build_tool_shims(
    build_root: &SafeOutputRoot,
    xdev_exe: &Path,
) -> Result<PathBuf, XdevError> {
    let shims_parent = build_root.open_subdir(Path::new("shims"))?;
    let shim_root = shims_parent.open_subdir(Path::new(DARWIN_TOOLS_SHIM_SUBDIR))?;
    let quoted_exe = shell_single_quote(&xdev_exe.to_string_lossy());
    for tool in DARWIN_BUILD_TOOLS {
        let root = if tool == "momc" {
            format!(
                " {}",
                shell_single_quote(&build_root.path().to_string_lossy())
            )
        } else {
            String::new()
        };
        let script = format!("#!/bin/sh\nexec {quoted_exe} __darwin-tool {tool}{root} \"$@\"\n");
        write_executable_shim(&shim_root, tool, &script)?;
    }
    Ok(shim_root.path().to_path_buf())
}

fn is_linux_runnable_tool(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    let Ok(read_len) = file.read(&mut magic) else {
        return false;
    };
    let Some(header) = magic.get(..read_len) else {
        return false;
    };
    header.starts_with(b"\x7fELF") || header.starts_with(b"#!")
}

fn read_sorted_dir_entries(
    dir: &Path,
    max_entries: usize,
) -> Result<Vec<(String, PathBuf)>, XdevError> {
    let iter = fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))?;
    let mut items = Vec::new();
    for entry_res in iter {
        let entry = entry_res.map_err(|err| XdevError::io(dir, &err))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("._") {
            continue;
        }
        items.push((name, entry.path()));
        if items.len() >= max_entries {
            break;
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(items)
}

fn ensure_platform_strings_defaults(root_dict: &mut plist::Dictionary) {
    if !root_dict.contains_key("DefaultProperties") {
        root_dict.insert(
            "DefaultProperties".to_owned(),
            plist::Value::Dictionary(plist::Dictionary::new()),
        );
    }
    let Some(props_dict) = root_dict
        .get_mut("DefaultProperties")
        .and_then(plist::Value::as_dictionary_mut)
    else {
        return;
    };
    if !props_dict.contains_key("STRINGS_FILE_INPUT_ENCODING") {
        props_dict.insert(
            "STRINGS_FILE_INPUT_ENCODING".to_owned(),
            plist::Value::String("utf-8".to_owned()),
        );
    }
    if !props_dict.contains_key("STRINGS_FILE_OUTPUT_ENCODING") {
        props_dict.insert(
            "STRINGS_FILE_OUTPUT_ENCODING".to_owned(),
            plist::Value::String("binary".to_owned()),
        );
    }
}

fn ios_ld_platform_token(plat_name: &str) -> Option<&'static str> {
    match plat_name {
        "iPhoneOS.platform" => Some("ios"),
        "iPhoneSimulator.platform" => Some("ios-simulator"),
        _ => None,
    }
}

fn ensure_platform_linker_version_defaults(root_dict: &mut plist::Dictionary, plat_name: &str) {
    let Some(ld_platform) = ios_ld_platform_token(plat_name) else {
        return;
    };
    let Some(props_dict) = root_dict
        .get_mut("DefaultProperties")
        .and_then(plist::Value::as_dictionary_mut)
    else {
        return;
    };
    let extra_flags = [
        "-Xlinker",
        "-platform_version",
        "-Xlinker",
        ld_platform,
        "-Xlinker",
        "$(IPHONEOS_DEPLOYMENT_TARGET)",
        "-Xlinker",
        "$(SDK_VERSION)",
    ];
    match props_dict.get_mut("OTHER_LDFLAGS") {
        None => {
            let mut arr = Vec::with_capacity(1 + extra_flags.len());
            arr.push(plist::Value::String("$(inherited)".to_owned()));
            arr.extend(
                extra_flags
                    .iter()
                    .map(|flag| plist::Value::String((*flag).to_owned())),
            );
            props_dict.insert("OTHER_LDFLAGS".to_owned(), plist::Value::Array(arr));
        }
        Some(plist::Value::Array(items)) => {
            if !items
                .iter()
                .any(|item| item.as_string() == Some("-platform_version"))
            {
                items.extend(
                    extra_flags
                        .iter()
                        .map(|flag| plist::Value::String((*flag).to_owned())),
                );
            }
        }
        Some(plist::Value::String(existing)) => {
            if !existing.contains("-platform_version") {
                if !existing.is_empty() {
                    existing.push(' ');
                }
                existing.push_str(&extra_flags.join(" "));
            }
        }
        Some(_) => {}
    }
}

fn write_patched_platform_info_plist(
    plat_root: &SafeOutputRoot,
    src_plist: &Path,
    plat_name: &str,
) -> Result<(), XdevError> {
    let meta = fs::metadata(src_plist).map_err(|err| XdevError::io(src_plist, &err))?;
    if meta.len() > MAX_PLATFORM_PLIST_BYTES {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "platform Info.plist exceeds {MAX_PLATFORM_PLIST_BYTES} bytes: {}",
                src_plist.display()
            ),
        ));
    }
    let raw = fs::read(src_plist).map_err(|err| XdevError::io(src_plist, &err))?;
    let Ok(mut doc) = plist::Value::from_reader(io::Cursor::new(&raw)) else {
        plat_root.write_if_changed(Path::new("Info.plist"), &raw)?;
        return Ok(());
    };
    if let Some(root_dict) = doc.as_dictionary_mut() {
        ensure_platform_strings_defaults(root_dict);
        ensure_platform_linker_version_defaults(root_dict, plat_name);
    }
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, &doc).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "failed to serialize platform Info.plist {}: {err}",
                src_plist.display()
            ),
        )
    })?;
    plat_root.write_if_changed(Path::new("Info.plist"), &xml)?;
    Ok(())
}

#[cfg(unix)]
fn link_sibling_entries(
    dest_root: &SafeOutputRoot,
    src_dir: &Path,
    skip_names: &[&str],
) -> Result<(), XdevError> {
    for (name, src_path) in read_sorted_dir_entries(src_dir, MAX_SDK_DIR_ENTRIES)? {
        if skip_names.contains(&name.as_str()) {
            continue;
        }
        let Ok(canonical) = fs::canonicalize(&src_path) else {
            continue;
        };
        dest_root.link_readonly(&canonical, Path::new(&name))?;
    }
    Ok(())
}

#[cfg(unix)]
fn link_platform_usr_bin(
    plat_bin: &SafeOutputRoot,
    src_plat_bin: &Path,
    tools_shims_dir: &Path,
    xdev_exe: Option<&Path>,
) -> Result<(), XdevError> {
    if src_plat_bin.is_dir() {
        for (name, src_path) in read_sorted_dir_entries(src_plat_bin, MAX_SDK_DIR_ENTRIES)? {
            if DARWIN_BUILD_TOOLS.contains(&name.as_str()) && !is_linux_runnable_tool(&src_path) {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(&src_path) else {
                continue;
            };
            if name == "swift-plugin-server"
                && is_linux_runnable_tool(&canonical)
                && let Some(exe) = xdev_exe
            {
                let quoted_exe = shell_single_quote(&exe.to_string_lossy());
                let quoted_server = shell_single_quote(&canonical.to_string_lossy());
                let script = format!(
                    "#!/bin/sh\nexec {quoted_exe} __darwin-tool swift-plugin-server {quoted_server} \"$@\"\n"
                );
                write_executable_shim(plat_bin, "swift-plugin-server", &script)?;
            } else {
                plat_bin.link_readonly(&canonical, Path::new(&name))?;
            }
        }
    }
    for tool in DARWIN_BUILD_TOOLS {
        if !is_linux_runnable_tool(&src_plat_bin.join(tool)) {
            plat_bin.link_readonly(&tools_shims_dir.join(tool), Path::new(tool))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn materialize_platform_overlay(
    platforms_root: &SafeOutputRoot,
    src_plat: &Path,
    plat_name: &str,
    tools_shims_dir: &Path,
    xdev_exe: Option<&Path>,
) -> Result<(), XdevError> {
    let plat_root = platforms_root.open_subdir(Path::new(plat_name))?;
    let info_plist = src_plat.join("Info.plist");
    if info_plist.is_file() {
        write_patched_platform_info_plist(&plat_root, &info_plist, plat_name)?;
    }
    link_sibling_entries(&plat_root, src_plat, &["Info.plist", "Developer"])?;

    let src_plat_dev = src_plat.join("Developer");
    if !src_plat_dev.is_dir() {
        return Ok(());
    }
    let plat_dev = plat_root.open_subdir(Path::new("Developer"))?;
    link_sibling_entries(&plat_dev, &src_plat_dev, &["usr"])?;

    let plat_usr = plat_dev.open_subdir(Path::new("usr"))?;
    let src_plat_usr = src_plat_dev.join("usr");
    if src_plat_usr.is_dir() {
        link_sibling_entries(&plat_usr, &src_plat_usr, &["bin"])?;
    }

    let plat_bin = plat_usr.open_subdir(Path::new("bin"))?;
    link_platform_usr_bin(
        &plat_bin,
        &src_plat_usr.join("bin"),
        tools_shims_dir,
        xdev_exe,
    )
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    u64::try_from(buf.len())
        .is_ok_and(|len| len <= max_bytes)
        .then_some(buf)
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn find_host_libcxx_stdlib_shim(
    swift_bin: Option<&Path>,
    swift_cpp_include: Option<&Path>,
) -> Option<PathBuf> {
    let mut candidates = Vec::with_capacity(3);
    if let Some(inc_dir) = swift_cpp_include
        && let Some(usr_dir) = inc_dir.parent()
    {
        candidates.push(usr_dir.join("lib/swift/linux/libcxxstdlibshim.h"));
    }
    if let Some(bin) = swift_bin {
        if let Some(usr_dir) = bin.parent().and_then(Path::parent) {
            candidates.push(usr_dir.join("lib/swift/linux/libcxxstdlibshim.h"));
        }
        if let Ok(canonical_bin) = fs::canonicalize(bin)
            && let Some(usr_dir) = canonical_bin.parent().and_then(Path::parent)
        {
            candidates.push(usr_dir.join("lib/swift/linux/libcxxstdlibshim.h"));
        }
    }
    for candidate in candidates {
        let Ok(resolved) = fs::canonicalize(&candidate) else {
            continue;
        };
        if let Ok(meta) = fs::metadata(&resolved)
            && meta.is_file()
            && meta.len() <= MAX_LIBCXX_SHIM_BYTES
        {
            return Some(resolved);
        }
    }
    None
}

#[cfg(unix)]
fn open_overlay_subdir(parent: &SafeOutputRoot, name: &str) -> Result<SafeOutputRoot, XdevError> {
    let mut comps = Path::new(name).components();
    if !matches!(comps.next(), Some(std::path::Component::Normal(_))) || comps.next().is_some() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid overlay subdirectory name: {name}"),
        ));
    }
    let slot = parent.path().join(name);
    if let Ok(meta) = fs::symlink_metadata(&slot)
        && meta.file_type().is_symlink()
    {
        fs::remove_file(&slot).map_err(|err| XdevError::io(&slot, &err))?;
    }
    parent.open_subdir(Path::new(name))
}

#[cfg(unix)]
fn collect_platforms_needing_libcxx_shim(
    src_swift_dir: &Path,
    host_bytes: &[u8],
) -> Result<Vec<(String, PathBuf)>, XdevError> {
    if !bytes_contain(host_bytes, SWIFT_FUNCTION_WRAPPER_MARKER) {
        return Ok(Vec::new());
    }
    let mut upgraded = Vec::new();
    for (name, entry_path) in read_sorted_dir_entries(src_swift_dir, MAX_SDK_DIR_ENTRIES)? {
        if !entry_path.is_dir() {
            continue;
        }
        let shim_path = entry_path.join("libcxxstdlibshim.h");
        if let Some(sdk_bytes) = read_bounded_bytes(&shim_path, MAX_LIBCXX_SHIM_BYTES)
            && !bytes_contain(&sdk_bytes, SWIFT_FUNCTION_WRAPPER_MARKER)
        {
            upgraded.push((name, entry_path));
        }
    }
    Ok(upgraded)
}

#[cfg(unix)]
fn materialize_toolchains_libcxx_overlay(
    dev_root: &SafeOutputRoot,
    src_dev: &Path,
    host_shim: &Path,
) -> Result<bool, XdevError> {
    let src_swift = src_dev.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift");
    if !src_swift.is_dir() {
        return Ok(false);
    }
    let Some(host_bytes) = read_bounded_bytes(host_shim, MAX_LIBCXX_SHIM_BYTES) else {
        return Ok(false);
    };
    let upgraded = collect_platforms_needing_libcxx_shim(&src_swift, &host_bytes)?;
    if upgraded.is_empty() {
        return Ok(false);
    }

    let mut cur_dest = open_overlay_subdir(dev_root, "Toolchains")?;
    let mut cur_src = src_dev.join("Toolchains");
    for child in ["XcodeDefault.xctoolchain", "usr", "lib", "swift"] {
        link_sibling_entries(&cur_dest, &cur_src, &[child])?;
        cur_dest = open_overlay_subdir(&cur_dest, child)?;
        cur_src = cur_src.join(child);
    }

    for (name, src_entry) in read_sorted_dir_entries(&src_swift, MAX_SDK_DIR_ENTRIES)? {
        if upgraded.iter().any(|(plat, _)| plat == &name) {
            let plat_root = open_overlay_subdir(&cur_dest, &name)?;
            link_sibling_entries(&plat_root, &src_entry, &["libcxxstdlibshim.h"])?;
            plat_root.write_if_changed(Path::new("libcxxstdlibshim.h"), &host_bytes)?;
        } else if let Ok(canonical) = fs::canonicalize(&src_entry) {
            cur_dest.link_readonly(&canonical, Path::new(&name))?;
        }
    }
    Ok(true)
}

/// Materializes a read-only overlay of `darwin_sdk_root/Developer/Platforms` strictly inside
/// `<build_root>/shims/darwin-overlay/Developer/Platforms`, injecting Linux `actool`, `ibtool`,
/// and `xcstringstool` shims plus the `swift-plugin-server` proxy into each platform's
/// `Developer/usr/bin` and patching `STRINGS_FILE_INPUT_ENCODING` / `STRINGS_FILE_OUTPUT_ENCODING`
/// in each platform's `Info.plist` without mutating the source SDK bundle.
///
/// When `host_libcxx_shim` provides `__SwiftFunctionWrapper` (Swift `>= 6.4`) and an older
/// Darwin SDK's `libcxxstdlibshim.h` lacks it, materializes `Developer/Toolchains` in the overlay
/// with upgraded per-platform `libcxxstdlibshim.h` headers while symlinking all other entries.
///
/// # Errors
///
/// Returns [`XdevError`] if writing files or symlinks inside [`SafeOutputRoot`] fails.
#[cfg(unix)]
pub fn prepare_darwin_platform_overlay(
    build_root: &SafeOutputRoot,
    darwin_sdk_root: &Path,
    tools_shims_dir: &Path,
    xdev_exe: Option<&Path>,
    host_libcxx_shim: Option<&Path>,
) -> Result<Option<PathBuf>, XdevError> {
    let src_dev = darwin_sdk_root.join("Developer");
    let src_platforms = src_dev.join("Platforms");
    if !src_platforms.is_dir() {
        return Ok(None);
    }
    let shims_parent = build_root.open_subdir(Path::new("shims"))?;
    let overlay_root = shims_parent.open_subdir(Path::new(DARWIN_OVERLAY_SHIM_SUBDIR))?;
    let dev_root = overlay_root.open_subdir(Path::new("Developer"))?;
    let overlaid_toolchains = match host_libcxx_shim {
        Some(shim) => materialize_toolchains_libcxx_overlay(&dev_root, &src_dev, shim)?,
        None => false,
    };
    if overlaid_toolchains {
        link_sibling_entries(&dev_root, &src_dev, &["Platforms", "Toolchains"])?;
    } else {
        link_sibling_entries(&dev_root, &src_dev, &["Platforms"])?;
    }
    let platforms_root = dev_root.open_subdir(Path::new("Platforms"))?;
    for (name, src_plat) in read_sorted_dir_entries(&src_platforms, MAX_PLATFORMS)? {
        if name.ends_with(".platform") && src_plat.is_dir() {
            materialize_platform_overlay(
                &platforms_root,
                &src_plat,
                &name,
                tools_shims_dir,
                xdev_exe,
            )?;
        }
    }
    Ok(Some(platforms_root.path().to_path_buf()))
}

/// Non-Unix stub returning `Ok(None)` when symlink platform overlays are unsupported.
///
/// # Errors
///
/// Never returns an error on non-Unix hosts.
#[cfg(not(unix))]
pub fn prepare_darwin_platform_overlay(
    _build_root: &SafeOutputRoot,
    _darwin_sdk_root: &Path,
    _tools_shims_dir: &Path,
    _xdev_exe: Option<&Path>,
    _host_libcxx_shim: Option<&Path>,
) -> Result<Option<PathBuf>, XdevError> {
    Ok(None)
}

/// Materializes Darwin tool shims and the isolated `Developer/Platforms` overlay for direct
/// `SwiftBuild` invocations when `xdev_exe` is known.
///
/// # Errors
///
/// Returns [`XdevError`] if materializing the shims or platform overlay fails.
pub fn prepare_darwin_platform_overlay_for_build(
    build_root: &SafeOutputRoot,
    darwin_sdk_root: &Path,
    xdev_exe: Option<&Path>,
    host_swift_bin: Option<&Path>,
    swift_cpp_include: Option<&Path>,
) -> Result<Option<PathBuf>, XdevError> {
    let Some(exe) = xdev_exe else {
        return Ok(None);
    };
    let tools_dir = prepare_darwin_build_tool_shims(build_root, exe)?;
    let host_shim = find_host_libcxx_stdlib_shim(host_swift_bin, swift_cpp_include);
    prepare_darwin_platform_overlay(
        build_root,
        darwin_sdk_root,
        &tools_dir,
        Some(exe),
        host_shim.as_deref(),
    )
}

/// POSIX shell preamble that mirrors `<pkg>/Package.resolved` into `<pkg>/xtool/.xtool-tmp/`
/// before `swift` / `swift-build` runs with `--disable-automatic-resolution`. Upstream `xtool`
/// creates `xtool/.xtool-tmp/Package.swift` without copying `Package.resolved`, which causes
/// `SwiftPM` to reject branch-based dependencies (for example `branch: "main"`).
const XTOOL_SYNC_RESOLVED_SH: &str = "\
xdev_sync_resolved() {\n\
  _pkg=\"$PWD\"\n\
  _next=0\n\
  for _a in \"$@\"; do\n\
    if [ \"$_next\" = \"1\" ]; then _pkg=\"$_a\"; _next=0; continue; fi\n\
    case \"$_a\" in\n\
      --package-path) _next=1 ;;\n\
      --package-path=*) _pkg=\"${_a#--package-path=}\" ;;\n\
    esac\n\
  done\n\
  _pkg=\"${_pkg%/}\"\n\
  case \"$_pkg\" in\n\
    xtool/.xtool-tmp|*/xtool/.xtool-tmp)\n\
      _root=\"${_pkg%/xtool/.xtool-tmp}\"\n\
      [ -n \"$_root\" ] || _root=\".\"\n\
      if [ -d \"$_pkg\" ] && [ ! -L \"$_pkg\" ] && [ ! -L \"$_root/xtool\" ] && [ -f \"$_pkg/Package.swift\" ] && [ -f \"$_root/Package.resolved\" ] && [ ! -L \"$_root/Package.resolved\" ] && [ ! -L \"$_pkg/Package.resolved\" ]; then\n\
        cmp -s \"$_root/Package.resolved\" \"$_pkg/Package.resolved\" 2>/dev/null || /bin/cp -f \"$_root/Package.resolved\" \"$_pkg/Package.resolved\" 2>/dev/null || cp -f \"$_root/Package.resolved\" \"$_pkg/Package.resolved\" 2>/dev/null || true\n\
      fi\n\
      ;;\n\
  esac\n\
}\n\
xdev_sync_resolved \"$@\"\n";

const ADAPT_SDK_CHECKOUTS_PARSE_SH: &str = "\
xdev_adapt_sdk_checkouts() {\n\
  _pkg=\"$PWD\"\n\
  _scratch=\"\"\n\
  _next=\"\"\n\
  for _a in \"$@\"; do\n\
    if [ \"$_next\" = \"pkg\" ]; then _pkg=\"$_a\"; _next=\"\"; continue; fi\n\
    if [ \"$_next\" = \"scratch\" ]; then _scratch=\"$_a\"; _next=\"\"; continue; fi\n\
    case \"$_a\" in\n\
      --) break ;;\n\
      --package-path) _next=\"pkg\" ;;\n\
      --package-path=*) _pkg=\"${_a#--package-path=}\" ;;\n\
      --scratch-path|--build-path) _next=\"scratch\" ;;\n\
      --scratch-path=*) _scratch=\"${_a#--scratch-path=}\" ;;\n\
      --build-path=*) _scratch=\"${_a#--build-path=}\" ;;\n\
    esac\n\
  done\n\
  _pkg=\"${_pkg%/}\"\n\
  if [ -z \"$_scratch\" ]; then\n\
    case \"$_pkg\" in\n\
      xtool/.xtool-tmp|*/xtool/.xtool-tmp)\n\
        _root=\"${_pkg%/xtool/.xtool-tmp}\"\n\
        [ -n \"$_root\" ] || _root=\".\"\n\
        if [ ! -L \"$_root/.build\" ] && [ -d \"$_root/.build/checkouts\" ]; then\n\
          _scratch=\"$_root/.build\"\n\
        else\n\
          _scratch=\"$_pkg/.build\"\n\
        fi\n\
        ;;\n\
      *) _scratch=\"$_pkg/.build\" ;;\n\
    esac\n\
  fi\n\
  _scratch=\"${_scratch%/}\"\n\
  if [ -n \"$_scratch\" ] && [ ! -L \"$_scratch\" ] && [ -d \"$_scratch/checkouts\" ] && [ ! -L \"$_scratch/checkouts\" ] && ";

fn render_adapt_sdk_checkouts_preamble(
    xdev_exe: Option<&Path>,
    sdk_compat: Option<&SdkSwiftCompatInfo>,
) -> Option<String> {
    let (exe, compat) = (xdev_exe?, sdk_compat?);
    let quoted_exe = shell_single_quote(&exe.to_string_lossy());
    let quoted_sdk_ver = shell_single_quote(&compat.sdk_version);
    let swift_ver_flag = compat
        .sdk_swift_version
        .map_or_else(String::new, |(maj, min)| {
            format!("--sdk-swift-version '{maj}.{min}' ")
        });
    Some(format!(
        "{ADAPT_SDK_CHECKOUTS_PARSE_SH}[ -x {quoted_exe} ]; then\n    \
         {quoted_exe} __darwin-tool adapt-sdk-swift --sdk-version {quoted_sdk_ver} {swift_ver_flag}\"$_scratch/checkouts\" || exit $?\n  fi\n}}\n"
    ))
}

fn collect_swift_injected_flags(opts: &SwiftToolPathOptions<'_>) -> Option<String> {
    let mut flag_parts = Vec::new();
    if let Some(include_dir) = opts.swift_cpp_include {
        let inc_flag = shell_single_quote(&format!("-I{}", include_dir.display()));
        flag_parts.push(format!(
            "-Xcc {inc_flag} -Xcxx {inc_flag} -Xswiftc -Xcc -Xswiftc {inc_flag}"
        ));
    }
    if let Some(guard_dir) = opts.swift_objc_guard_dir {
        let guard_flag = shell_single_quote(&format!("-I{}", guard_dir.display()));
        flag_parts.push(format!("-Xcc {guard_flag}"));
    }
    (!flag_parts.is_empty()).then(|| flag_parts.join(" "))
}

pub(crate) fn swift_shim_header(base_path: &str) -> String {
    format!("#!/bin/sh\nexport PATH={}\n", shell_single_quote(base_path))
}

fn render_swift_shim_scripts(
    base_path: &str,
    opts: &SwiftToolPathOptions<'_>,
    overlay_platforms: Option<&Path>,
    sdk_compat: Option<&SdkSwiftCompatInfo>,
) -> (String, String) {
    let quoted_swift = shell_single_quote(&opts.swift_bin.to_string_lossy());
    let header = swift_shim_header(base_path);
    let overlay_block = overlay_platforms.map_or_else(String::new, |platforms_dir| {
        let quoted_overlay = shell_single_quote(&platforms_dir.to_string_lossy());
        format!(
            "if [ -n \"${{XCODE_EXTRA_PLATFORM_FOLDERS:-}}\" ]; then\n  export XCODE_EXTRA_PLATFORM_FOLDERS={quoted_overlay}\nfi\n"
        )
    });
    let injected = collect_swift_injected_flags(opts);
    let adapt_preamble = render_adapt_sdk_checkouts_preamble(opts.xdev_exe, sdk_compat);
    let adapt_def = adapt_preamble.as_deref().unwrap_or("");
    let adapt_call_indented = if adapt_preamble.is_some() {
        "  xdev_adapt_sdk_checkouts \"$@\"\n"
    } else {
        ""
    };
    let adapt_call = if adapt_preamble.is_some() {
        "xdev_adapt_sdk_checkouts \"$@\"\n"
    } else {
        ""
    };
    let build_args = injected
        .as_deref()
        .map_or_else(|| "build".to_owned(), |flags| format!("build {flags}"));
    let swift_exec = if injected.is_some() || adapt_preamble.is_some() {
        format!(
            "if [ \"${{1:-}}\" = \"build\" ]; then\n  shift\n{adapt_call_indented}  exec {quoted_swift} {build_args} \"$@\"\nfi\nexec {quoted_swift} \"$@\"\n"
        )
    } else {
        format!("exec {quoted_swift} \"$@\"\n")
    };
    let swift_shim =
        format!("{header}{overlay_block}{XTOOL_SYNC_RESOLVED_SH}{adapt_def}{swift_exec}");
    let swift_build_shim = format!(
        "{header}{overlay_block}{XTOOL_SYNC_RESOLVED_SH}{adapt_def}{adapt_call}exec {quoted_swift} {build_args} \"$@\"\n"
    );
    (swift_shim, swift_build_shim)
}

fn write_swift_wrapper_shims(
    build_root: &SafeOutputRoot,
    base_path: &str,
    opts: &SwiftToolPathOptions<'_>,
    overlay_platforms: Option<&Path>,
    sdk_compat: Option<&SdkSwiftCompatInfo>,
) -> Result<PathBuf, XdevError> {
    let shims_parent = build_root.open_subdir(Path::new("shims"))?;
    let wrapper_root = shims_parent.open_subdir(Path::new(opts.wrapper_subdir))?;
    let (swift_shim, swift_build_shim) =
        render_swift_shim_scripts(base_path, opts, overlay_platforms, sdk_compat);
    write_executable_shim(&wrapper_root, "swift", &swift_shim)?;
    write_executable_shim(&wrapper_root, "swift-build", &swift_build_shim)?;
    Ok(wrapper_root.path().to_path_buf())
}

fn path_contains_dir(path_env: &str, candidate: &Path) -> bool {
    std::env::split_paths(path_env).any(|entry| entry == candidate)
}

/// Builds the isolated `PATH` for `xtool` / `SwiftBuild` subprocesses, materializing Darwin tool
/// shims, an optional `Developer/Platforms` overlay, and `swift` / `swift-build` wrappers when
/// an overlay or C++ include directory is configured.
///
/// # Errors
///
/// Returns [`XdevError`] if materializing the shims, overlay, or `swift` wrappers fails.
pub fn build_swift_tool_path_with_options(
    build_root: &SafeOutputRoot,
    opts: &SwiftToolPathOptions<'_>,
) -> Result<String, XdevError> {
    let mut base_path = prepend_swift_path(opts.swift_bin, opts.existing_path);
    if let Some(sdk_root) = opts.darwin_sdk_root {
        let toolset_bin = sdk_root.join("toolset/bin");
        if toolset_bin.is_dir() && !path_contains_dir(&base_path, &toolset_bin) {
            base_path = if base_path.is_empty() {
                toolset_bin.display().to_string()
            } else {
                format!("{}:{base_path}", toolset_bin.display())
            };
        }
    }
    let mut overlay_platforms = None;
    if let Some(exe) = opts.xdev_exe {
        let tools_dir = prepare_darwin_build_tool_shims(build_root, exe)?;
        if base_path.is_empty() {
            base_path = tools_dir.display().to_string();
        } else {
            base_path = format!("{base_path}:{}", tools_dir.display());
        }
        if let Some(sdk_root) = opts.darwin_sdk_root {
            let host_shim =
                find_host_libcxx_stdlib_shim(Some(opts.swift_bin), opts.swift_cpp_include);
            overlay_platforms = prepare_darwin_platform_overlay(
                build_root,
                sdk_root,
                &tools_dir,
                Some(exe),
                host_shim.as_deref(),
            )?;
        }
    }
    let sdk_compat = opts
        .darwin_sdk_root
        .and_then(|sdk| probe_darwin_sdk_compat_cached(sdk, opts.cache_base));
    if overlay_platforms.is_none()
        && opts.swift_cpp_include.is_none()
        && opts.swift_objc_guard_dir.is_none()
        && !(opts.xdev_exe.is_some() && sdk_compat.is_some())
    {
        return Ok(base_path);
    }
    let wrapper_dir = write_swift_wrapper_shims(
        build_root,
        &base_path,
        opts,
        overlay_platforms.as_deref(),
        sdk_compat.as_ref(),
    )?;
    if base_path.is_empty() {
        Ok(wrapper_dir.display().to_string())
    } else {
        Ok(format!("{}:{base_path}", wrapper_dir.display()))
    }
}

/// Builds the `PATH` value for `xtool` / `SwiftBuild` subprocesses using an explicit XDG
/// `cache_base` to cache Darwin SDK Swift compatibility probes across builds.
///
/// # Errors
///
/// Returns [`XdevError`] if materializing the Darwin tool shims or platform overlay fails.
pub fn build_swift_tool_path_cached(
    build_root: &SafeOutputRoot,
    swift_bin: &Path,
    existing_path: &str,
    xdev_exe: Option<&Path>,
    darwin_sdk_root: Option<&Path>,
    cache_base: Option<&Path>,
) -> Result<String, XdevError> {
    build_swift_tool_path_with_options(
        build_root,
        &SwiftToolPathOptions {
            swift_bin,
            existing_path,
            xdev_exe,
            darwin_sdk_root,
            swift_cpp_include: None,
            swift_objc_guard_dir: None,
            wrapper_subdir: SWIFT_WRAPPER_SHIM_SUBDIR,
            cache_base,
        },
    )
}

/// Builds the `PATH` value for `xtool` / `SwiftBuild` subprocesses: `<swift_bin_dir>` first,
/// `existing_path` middle, `<build_root>/shims/darwin-tools` appended when `xdev_exe` is known,
/// and an isolated `swift` wrapper prepended when `darwin_sdk_root` provides `Developer/Platforms`.
///
/// # Errors
///
/// Returns [`XdevError`] if materializing the Darwin tool shims or platform overlay fails.
pub fn build_swift_tool_path(
    build_root: &SafeOutputRoot,
    swift_bin: &Path,
    existing_path: &str,
    xdev_exe: Option<&Path>,
    darwin_sdk_root: Option<&Path>,
) -> Result<String, XdevError> {
    build_swift_tool_path_cached(
        build_root,
        swift_bin,
        existing_path,
        xdev_exe,
        darwin_sdk_root,
        None,
    )
}

/// Runs one rasterizer and moves the PNG it wrote to `dst_png`.
///
/// `add_args` receives the path the tool must write. That path, the tool's temporary files, and its
/// profile stay in a scratch directory beside `dst_png`, which is removed afterwards. On failure no
/// file is left at `dst_png`.
pub(crate) fn run_rasterizer(
    bin: &Path,
    dst_png: &Path,
    add_args: impl FnOnce(&mut Command, &Path),
) -> bool {
    let (Some(parent), Some(name)) = (dst_png.parent(), dst_png.file_name()) else {
        return false;
    };
    let scratch = parent.join(format!(".{}.raster", name.to_string_lossy()));
    drop(fs::remove_dir_all(&scratch));
    if fs::create_dir(&scratch).is_err() {
        return false;
    }
    let out = scratch.join("out.png");
    let mut command = Command::new(bin);
    add_args(&mut command, &out);
    let status = command
        .env("TMPDIR", &scratch)
        .env("MAGICK_TMPDIR", &scratch)
        .env("MAGICK_TEMPORARY_PATH", &scratch)
        .env("INKSCAPE_PROFILE_DIR", &scratch)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let ok = status.is_ok_and(|s| s.success())
        && fs::symlink_metadata(&out).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
        && fs::rename(&out, dst_png).is_ok();
    if !ok {
        drop(fs::remove_file(dst_png));
    }
    drop(fs::remove_dir_all(&scratch));
    ok
}

enum PdfRasterizer {
    Pdftocairo(PathBuf),
    Pdftoppm(PathBuf),
    ImageMagick(PathBuf),
}

/// Finds a PDF converter, preferring `pdftocairo` because `pdftoppm` (from the same Poppler
/// package) paints an opaque white page behind the image.
fn find_pdf_rasterizer(env: &EnvSnapshot) -> Option<PdfRasterizer> {
    let find = |name| find_executable_in_env(env, name);
    find("pdftocairo")
        .map(PdfRasterizer::Pdftocairo)
        .or_else(|| find("pdftoppm").map(PdfRasterizer::Pdftoppm))
        .or_else(|| find("magick").map(PdfRasterizer::ImageMagick))
        .or_else(|| find("convert").map(PdfRasterizer::ImageMagick))
}

fn rasterize_pdf_to_png(tool: &PdfRasterizer, pdf_path: &Path, dst_png: &Path, scale: u8) -> bool {
    let dpi = match scale {
        2 => "144",
        3 => "216",
        _ => "72",
    };
    // The Poppler tools append `.png` to the output path themselves.
    match tool {
        PdfRasterizer::Pdftocairo(bin) => run_rasterizer(bin, dst_png, |command, out| {
            command
                .args(["-png", "-transp", "-singlefile", "-r", dpi])
                .arg(pdf_path)
                .arg(out.with_extension(""));
        }),
        PdfRasterizer::Pdftoppm(bin) => run_rasterizer(bin, dst_png, |command, out| {
            command
                .args(["-png", "-singlefile", "-r", dpi])
                .arg(pdf_path)
                .arg(out.with_extension(""));
        }),
        PdfRasterizer::ImageMagick(bin) => run_rasterizer(bin, dst_png, |command, out| {
            command
                .args(["-background", "none", "-density", dpi])
                .arg(format!("{}[0]", pdf_path.display()))
                // Timestamps would make the PNG differ between builds.
                .arg("-strip")
                .arg(out);
        }),
    }
}

fn rasterize_vector_asset(
    svg_tool: Option<&SvgRasterizer>,
    pdf_tool: Option<&PdfRasterizer>,
    src: &Path,
    dst_png: &Path,
    scale: u8,
) -> bool {
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);
    match ext.as_str() {
        "svg" => svg_tool.is_some_and(|tool| rasterize_svg_to_png(tool, src, dst_png, scale)),
        "pdf" => pdf_tool.is_some_and(|tool| rasterize_pdf_to_png(tool, src, dst_png, scale)),
        _ => false,
    }
}

/// Runs `actool`, converting SVG and PDF images with the tools found in `env`.
///
/// Images that could not be converted are reported on `stderr` and left out of `Assets.car`.
pub(crate) fn run_actool_with_rasterizers(
    args: &[String],
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let svg_tool = find_svg_rasterizer(env);
    let pdf_tool = find_pdf_rasterizer(env);
    let converted = Mutex::new(BTreeMap::<PathBuf, bool>::new());
    let raster = |src: &Path, dst: &Path, scale: u8| -> bool {
        let ok = rasterize_vector_asset(svg_tool.as_ref(), pdf_tool.as_ref(), src, dst, scale);
        *converted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(src.to_path_buf())
            .or_default() |= ok;
        ok
    };
    // Warnings go first, so that they never end up inside or after the results a caller may parse.
    let mut results = Vec::new();
    let code = run_actool(args, Some(&raster), &mut results, stderr);
    let missing: Vec<PathBuf> = converted
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .into_iter()
        .filter_map(|(src, ok)| (!ok).then_some(src))
        .collect();
    warn_unconverted_images(&missing, "svg", svg_tool.is_some(), stderr);
    warn_unconverted_images(&missing, "pdf", pdf_tool.is_some(), stderr);
    if stdout.write_all(&results).is_err() {
        return 1;
    }
    code
}

/// Warns once about all images in `missing` with the given lowercase `extension`.
fn warn_unconverted_images(
    missing: &[PathBuf],
    extension: &str,
    has_tool: bool,
    stderr: &mut dyn Write,
) {
    let names: Vec<String> = missing
        .iter()
        .filter(|src| {
            src.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        })
        .map(|src| {
            let set = src.parent().and_then(Path::file_name).unwrap_or_default();
            let file = src.file_name().unwrap_or_default();
            Path::new(set).join(file).display().to_string()
        })
        .collect();
    if names.is_empty() {
        return;
    }
    let mut listed = names
        .iter()
        .take(WARNED_IMAGES_MAX)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(more) = names
        .len()
        .checked_sub(WARNED_IMAGES_MAX)
        .filter(|n| *n > 0)
    {
        listed = format!("{listed}, and {more} more");
    }
    let kind = extension.to_ascii_uppercase();
    let reason = if has_tool {
        format!("the installed {kind} converter failed")
    } else {
        format!("no {kind} converter is installed")
    };
    let tools = if extension == "pdf" {
        "`pdftocairo` or `pdftoppm` (poppler-utils) or `magick` (ImageMagick)"
    } else {
        "`rsvg-convert` (librsvg), `resvg`, `magick` (ImageMagick), or `inkscape`"
    };
    drop(writeln!(
        stderr,
        "[xdev] warning: {kind} images are missing from Assets.car because {reason}: {listed}; \
         install {tools}, then rebuild with `xdev run:ios --no-build-cache`"
    ));
}

/// Dispatches `xdev __darwin-tool <tool> [args...]` with explicit `stdin`/`stdout`/`stderr`.
pub fn run_darwin_tool_with_stdin(
    tool: &str,
    args: &[String],
    env: &EnvSnapshot,
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match tool {
        "momc" => crate::momc::run(args, stdout, stderr),
        "xcstringstool" => run_xcstringstool(args, stdout, stderr),
        "ibtool" => run_ibtool(args, stdout, stderr),
        "actool" => run_actool_with_rasterizers(args, env, stdout, stderr),
        "swift-plugin-server" => {
            crate::plugin_proxy::run_swift_plugin_server_proxy(args, stdin, stdout, stderr)
        }
        "adapt-sdk-swift" => crate::swift_sdk_compat::run_adapt_sdk_swift_tool(args, stderr),
        unknown => {
            drop(writeln!(stderr, "unknown darwin build tool: {unknown}"));
            1
        }
    }
}

/// Dispatches `xdev __darwin-tool <tool> [args...]` to the matching pure-Rust implementation.
pub fn run_darwin_tool(
    tool: &str,
    args: &[String],
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let mut empty_stdin = io::empty();
    run_darwin_tool_with_stdin(tool, args, env, &mut empty_stdin, stdout, stderr)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::test_support::{make_executable, mock_rasterizer_env, write_vector_imageset};

    #[test]
    fn prepares_darwin_tool_shims_and_appends_to_swift_path() {
        let dir = TempDir::new().unwrap();
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let swift_bin = dir.path().join("swift-bin/swift");
        let fake_xdev = dir.path().join("bin/xdev binary");

        let no_exe = build_swift_tool_path(
            &build_root,
            &swift_bin,
            "/usr/local/bin:/usr/bin",
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            no_exe,
            format!(
                "{}:/usr/local/bin:/usr/bin",
                dir.path().join("swift-bin").display()
            )
        );
        assert!(!build_root.path().join("shims/darwin-tools/actool").exists());

        let with_exe = build_swift_tool_path(
            &build_root,
            &swift_bin,
            "/usr/local/bin:/usr/bin",
            Some(&fake_xdev),
            None,
        )
        .unwrap();
        let shims_dir = build_root.path().join("shims/darwin-tools");
        let parts: Vec<&str> = with_exe.split(':').collect();
        assert_eq!(
            parts.first().copied(),
            Some(dir.path().join("swift-bin").to_string_lossy().as_ref())
        );
        assert_eq!(
            parts.get(1..3),
            Some(["/usr/local/bin", "/usr/bin"].as_slice())
        );
        assert_eq!(
            parts.last().copied(),
            Some(shims_dir.to_string_lossy().as_ref())
        );

        let actool_script = fs::read_to_string(shims_dir.join("actool")).unwrap();
        assert!(actool_script.contains("__darwin-tool actool \"$@\""));
        assert!(actool_script.contains("xdev binary"));
        let ibtool_script = fs::read_to_string(shims_dir.join("ibtool")).unwrap();
        assert!(ibtool_script.contains("__darwin-tool ibtool \"$@\""));
        let xcstrings_script = fs::read_to_string(shims_dir.join("xcstringstool")).unwrap();
        assert!(xcstrings_script.contains("__darwin-tool xcstringstool \"$@\""));
    }

    #[test]
    fn dispatches_darwin_tools_directly() {
        let env = EnvSnapshot::default();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let ver_code = run_darwin_tool(
            "actool",
            &[
                "--version".to_owned(),
                "--output-format".to_owned(),
                "xml1".to_owned(),
            ],
            &env,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(ver_code, 0);
        assert!(String::from_utf8_lossy(&stdout).contains("com.apple.actool.version"));

        stdout.clear();
        stderr.clear();
        let ib_code = run_darwin_tool(
            "ibtool",
            &[
                "--version".to_owned(),
                "--output-format".to_owned(),
                "xml1".to_owned(),
            ],
            &env,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(ib_code, 0);
        assert!(String::from_utf8_lossy(&stdout).contains("com.apple.ibtool.version"));

        stdout.clear();
        stderr.clear();
        let bad_code = run_darwin_tool("momc", &[], &env, &mut stdout, &mut stderr);
        assert_eq!(bad_code, 1);
        assert!(String::from_utf8_lossy(&stderr).contains("Core Data models"));
    }

    #[cfg(unix)]
    /// Compiles `catalog` into `<root>/out` and returns the exit code, `stdout`, and `stderr`.
    fn compile_catalog(root: &Path, catalog: &Path, env: &EnvSnapshot) -> (u8, String, String) {
        let args = [
            "--compile".to_owned(),
            root.join("out").display().to_string(),
            catalog.display().to_string(),
        ];
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let code = run_darwin_tool("actool", &args, env, &mut stdout, &mut stderr);
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    #[test]
    fn converts_vector_images_with_every_supported_tool() {
        for (tool, extension, expected_args) in [
            ("rsvg-convert", "svg", "-z 2 {src} -o {out}.png"),
            ("resvg", "svg", "--zoom 2 {src} {out}.png"),
            (
                "magick",
                "svg",
                "-background none -density 192 {src} -strip {out}.png",
            ),
            (
                "convert",
                "svg",
                "-background none -density 192 {src} -strip {out}.png",
            ),
            (
                "inkscape",
                "svg",
                "{src} --export-type=png --export-dpi=192 --export-filename={out}.png",
            ),
            (
                "pdftocairo",
                "pdf",
                "-png -transp -singlefile -r 144 {src} {out}",
            ),
            ("pdftoppm", "pdf", "-png -singlefile -r 144 {src} {out}"),
            (
                "magick",
                "pdf",
                "-background none -density 144 {src}[0] -strip {out}.png",
            ),
        ] {
            let dir = crate::test_support::canonical_tempdir().unwrap();
            let catalog = dir.path().join("Images.xcassets");
            write_vector_imageset(&catalog, "Logo", extension).unwrap();
            let env = mock_rasterizer_env(dir.path(), &[tool]).unwrap();
            let (code, _, stderr) = compile_catalog(dir.path(), &catalog, &env);
            assert_eq!((code, stderr.as_str()), (0, ""), "{tool}");

            let src = catalog.join(format!("Logo.imageset/Logo.{extension}"));
            let out = dir.path().join("out/.Logo@2x.png.raster/out");
            let expected = expected_args
                .replace("{src}", src.to_str().unwrap())
                .replace("{out}", out.to_str().unwrap());
            let calls = fs::read_to_string(dir.path().join(format!("{tool}.args"))).unwrap();
            assert_eq!(calls.lines().count(), 3, "{tool}");
            assert!(
                calls.lines().any(|call| call == expected),
                "{tool}: {calls}"
            );

            // Only results are left: no scratch directories and none of the tool's own files.
            let mut outputs: Vec<_> = fs::read_dir(dir.path().join("out"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            outputs.sort();
            assert_eq!(
                outputs,
                ["Assets.car", "Logo.png", "Logo@2x.png", "Logo@3x.png"],
                "{tool}"
            );
        }
    }

    #[test]
    fn prefers_converters_that_render_faithfully() {
        let dir = TempDir::new().unwrap();
        let catalog = dir.path().join("Images.xcassets");
        write_vector_imageset(&catalog, "Icon", "svg").unwrap();
        write_vector_imageset(&catalog, "Page", "pdf").unwrap();
        let env = mock_rasterizer_env(
            dir.path(),
            &["convert", "rsvg-convert", "pdftoppm", "pdftocairo"],
        )
        .unwrap();
        assert_eq!(compile_catalog(dir.path(), &catalog, &env).0, 0);
        for (tool, is_used) in [
            ("rsvg-convert", true),
            ("pdftocairo", true),
            ("convert", false),
            ("pdftoppm", false),
        ] {
            let log = dir.path().join(format!("{tool}.args"));
            assert_eq!(log.is_file(), is_used, "{tool}");
        }
    }

    #[test]
    fn warns_about_vector_images_that_could_not_be_converted() {
        let dir = TempDir::new().unwrap();
        let catalog = dir.path().join("Images.xcassets");
        for index in 1..=7 {
            write_vector_imageset(&catalog, &format!("Icon{index}"), "svg").unwrap();
        }
        write_vector_imageset(&catalog, "Page", "pdf").unwrap();
        let env = mock_rasterizer_env(dir.path(), &[]).unwrap();
        let (code, stdout, stderr) = compile_catalog(dir.path(), &catalog, &env);
        assert_eq!(code, 0);
        assert!(!stdout.contains("warning"));
        assert!(!dir.path().join("out/Assets.car").exists());
        let [svg, pdf] = stderr.lines().collect::<Vec<_>>()[..] else {
            panic!("expected one warning per format: {stderr}");
        };
        assert!(svg.contains("no SVG converter is installed: Icon1.imageset/Icon1.svg, "));
        assert!(svg.contains("Icon5.imageset/Icon5.svg, and 2 more; install `rsvg-convert`"));
        assert!(pdf.contains("no PDF converter is installed: Page.imageset/Page.pdf; install"));
        assert!(pdf.contains("`pdftoppm`"));

        let broken = dir.path().join("bin/rsvg-convert");
        fs::write(&broken, "#!/bin/sh\nexit 1\n").unwrap();
        make_executable(&broken).unwrap();
        let (code, _, stderr) = compile_catalog(dir.path(), &catalog, &env);
        assert_eq!(code, 0);
        assert!(stderr.contains("because the installed SVG converter failed: Icon1"));
    }

    fn create_mock_swift_logger(dir: &Path) -> (PathBuf, PathBuf) {
        let swift_dir = dir.join("swift-bin");
        fs::create_dir_all(&swift_dir).unwrap();
        let log_file = dir.join("swift-invocations.log");
        let mock_swift = swift_dir.join("swift");
        fs::write(
            &mock_swift,
            format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"${{XCODE_EXTRA_PLATFORM_FOLDERS:-}}\" \"$*\" >> {}\n",
                shell_single_quote(&log_file.to_string_lossy())
            ),
        )
        .unwrap();
        make_executable(&mock_swift).unwrap();
        (mock_swift, log_file)
    }

    #[cfg(unix)]
    fn create_fake_darwin_sdk_fixture(sdk_root: &Path) -> (String, String) {
        use std::os::unix::fs::symlink;

        let toolchains_clang =
            sdk_root.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang");
        fs::create_dir_all(&toolchains_clang).unwrap();
        fs::create_dir_all(sdk_root.join("toolset/bin")).unwrap();
        fs::write(
            sdk_root.join("OpenAppleMacrosServer"),
            b"#!/bin/sh\nexit 0\n",
        )
        .unwrap();

        let ios_plat = sdk_root.join("Developer/Platforms/iPhoneOS.platform");
        let ios_plist_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>DefaultProperties</key>\n\t<dict>\n\t\t<key>SDKROOT</key>\n\t\t<string>iphoneos</string>\n\t\t<key>STRINGS_FILE_OUTPUT_ENCODING</key>\n\t\t<string>binary</string>\n\t</dict>\n\t<key>Name</key>\n\t<string>iphoneos</string>\n</dict>\n</plist>\n";
        fs::create_dir_all(ios_plat.join("Developer/SDKs/iPhoneOS.sdk")).unwrap();
        fs::create_dir_all(ios_plat.join("Developer/Library")).unwrap();
        fs::create_dir_all(ios_plat.join("Developer/usr/lib")).unwrap();
        fs::create_dir_all(ios_plat.join("Developer/usr/bin")).unwrap();
        fs::write(ios_plat.join("Info.plist"), ios_plist_xml).unwrap();
        symlink(
            "../../../../../../OpenAppleMacrosServer",
            ios_plat.join("Developer/usr/bin/swift-plugin-server"),
        )
        .unwrap();

        let mac_plat = sdk_root.join("Developer/Platforms/MacOSX.platform");
        let mac_plist_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>DefaultProperties</key>\n\t<dict>\n\t\t<key>SDKROOT</key>\n\t\t<string>macosx</string>\n\t</dict>\n\t<key>Name</key>\n\t<string>macosx</string>\n</dict>\n</plist>\n";
        fs::create_dir_all(mac_plat.join("Developer/usr/bin")).unwrap();
        fs::write(mac_plat.join("Info.plist"), mac_plist_xml).unwrap();
        fs::write(
            mac_plat.join("Developer/usr/bin/actool"),
            [0xcf, 0xfa, 0xed, 0xfe],
        )
        .unwrap();
        fs::write(
            mac_plat.join("Developer/usr/bin/ibtool"),
            b"#!/bin/sh\necho custom\n",
        )
        .unwrap();
        (ios_plist_xml.to_owned(), mac_plist_xml.to_owned())
    }

    #[cfg(unix)]
    fn assert_patched_strings_defaults(plist_path: &Path) {
        let patched = plist::Value::from_file(plist_path).unwrap();
        let props = patched
            .as_dictionary()
            .unwrap()
            .get("DefaultProperties")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(
            props
                .get("STRINGS_FILE_INPUT_ENCODING")
                .and_then(plist::Value::as_string),
            Some("utf-8")
        );
        assert_eq!(
            props
                .get("STRINGS_FILE_OUTPUT_ENCODING")
                .and_then(plist::Value::as_string),
            Some("binary")
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepares_isolated_darwin_platform_overlay_without_mutating_sdk() {
        let dir = TempDir::new().unwrap();
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let (mock_swift, log_file) = create_mock_swift_logger(dir.path());
        let fake_xdev = dir.path().join("bin/xdev");
        let sdk_root = dir.path().join("darwin.artifactbundle");
        let (ios_plist_xml, mac_plist_xml) = create_fake_darwin_sdk_fixture(&sdk_root);
        let ios_plat = sdk_root.join("Developer/Platforms/iPhoneOS.platform");
        let mac_plat = sdk_root.join("Developer/Platforms/MacOSX.platform");
        let stale_ios_bin = build_root
            .path()
            .join("shims/darwin-overlay/Developer/Platforms/iPhoneOS.platform/Developer/usr/bin");
        fs::create_dir_all(&stale_ios_bin).unwrap();
        std::os::unix::fs::symlink(
            sdk_root.join("OpenAppleMacrosServer"),
            stale_ios_bin.join("swift-plugin-server"),
        )
        .unwrap();

        let swift_path = build_swift_tool_path(
            &build_root,
            &mock_swift,
            "/usr/bin",
            Some(&fake_xdev),
            Some(&sdk_root),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(ios_plat.join("Info.plist")).unwrap(),
            ios_plist_xml
        );
        assert_eq!(
            fs::read_to_string(mac_plat.join("Info.plist")).unwrap(),
            mac_plist_xml
        );
        for tool in DARWIN_BUILD_TOOLS {
            assert!(!ios_plat.join("Developer/usr/bin").join(tool).exists());
        }

        let overlay_dev = build_root.path().join("shims/darwin-overlay/Developer");
        let overlay_platforms = overlay_dev.join("Platforms");
        assert!(swift_path.starts_with(&format!(
            "{}:",
            build_root.path().join("shims/swift").display()
        )));
        let toolset_bin = sdk_root.join("toolset/bin");
        assert!(swift_path.contains(&toolset_bin.display().to_string()));
        let wrapper_script =
            fs::read_to_string(build_root.path().join("shims/swift/swift")).unwrap();
        assert!(wrapper_script.contains(&toolset_bin.display().to_string()));
        assert_eq!(
            fs::canonicalize(overlay_dev.join("Toolchains")).unwrap(),
            fs::canonicalize(sdk_root.join("Developer/Toolchains")).unwrap()
        );
        assert_patched_strings_defaults(&overlay_platforms.join("iPhoneOS.platform/Info.plist"));
        assert_patched_strings_defaults(&overlay_platforms.join("MacOSX.platform/Info.plist"));
        assert_overlay_usr_bins(build_root.path(), &sdk_root, &mac_plat, &overlay_platforms);
        assert_wrapper_env_redirect(build_root.path(), &log_file, &overlay_platforms);
    }

    #[cfg(unix)]
    fn assert_overlay_usr_bins(
        build_dir: &Path,
        sdk_root: &Path,
        mac_plat: &Path,
        overlay_platforms: &Path,
    ) {
        let overlay_ios_bin = overlay_platforms.join("iPhoneOS.platform/Developer/usr/bin");
        let plugin_server = overlay_ios_bin.join("swift-plugin-server");
        let plugin_meta = fs::symlink_metadata(&plugin_server).unwrap();
        assert!(plugin_meta.is_file() && !plugin_meta.file_type().is_symlink());
        let plugin_script = fs::read_to_string(&plugin_server).unwrap();
        assert!(plugin_script.contains("__darwin-tool swift-plugin-server"));
        assert!(
            plugin_script.contains(
                &fs::canonicalize(sdk_root.join("OpenAppleMacrosServer"))
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_eq!(
            fs::read(sdk_root.join("OpenAppleMacrosServer")).unwrap(),
            b"#!/bin/sh\nexit 0\n"
        );
        let tools_dir = build_dir.join("shims/darwin-tools");
        for tool in DARWIN_BUILD_TOOLS {
            assert_eq!(
                fs::read_link(overlay_ios_bin.join(tool)).unwrap(),
                tools_dir.join(tool)
            );
        }
        let overlay_mac_bin = overlay_platforms.join("MacOSX.platform/Developer/usr/bin");
        assert_eq!(
            fs::read_link(overlay_mac_bin.join("actool")).unwrap(),
            tools_dir.join("actool")
        );
        assert_eq!(
            fs::read_link(overlay_mac_bin.join("ibtool")).unwrap(),
            fs::canonicalize(mac_plat.join("Developer/usr/bin/ibtool")).unwrap()
        );
        assert_eq!(
            fs::read_link(overlay_mac_bin.join("xcstringstool")).unwrap(),
            tools_dir.join("xcstringstool")
        );
    }

    #[cfg(unix)]
    fn assert_wrapper_env_redirect(build_dir: &Path, log_file: &Path, overlay_platforms: &Path) {
        let wrapper_swift = build_dir.join("shims/swift/swift");
        crate::test_support::prepare_generated_shim(&wrapper_swift).unwrap();
        assert!(
            Command::new(&wrapper_swift)
                .env_remove("XCODE_EXTRA_PLATFORM_FOLDERS")
                .args(["--version"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new(&wrapper_swift)
                .env("XCODE_EXTRA_PLATFORM_FOLDERS", "/orig/platforms")
                .args(["build", "--triple", "arm64-apple-ios"])
                .status()
                .unwrap()
                .success()
        );
        let logged = fs::read_to_string(log_file).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines[0], "|--version");
        assert_eq!(
            lines[1],
            format!(
                "{}|build --triple arm64-apple-ios",
                overlay_platforms.display()
            )
        );
    }

    #[cfg(unix)]
    fn read_default_ldflags(plist_path: &Path) -> Option<Vec<String>> {
        let doc = plist::Value::from_file(plist_path).ok()?;
        let arr = doc
            .as_dictionary()?
            .get("DefaultProperties")?
            .as_dictionary()?
            .get("OTHER_LDFLAGS")?
            .as_array()?;
        Some(
            arr.iter()
                .filter_map(|v| v.as_string().map(str::to_owned))
                .collect(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn injects_platform_version_ldflags_into_ios_overlays_only() {
        let dir = TempDir::new().unwrap();
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let tools_dir =
            prepare_darwin_build_tool_shims(&build_root, Path::new("/bin/xdev")).unwrap();
        let sdk_root = dir.path().join("darwin.artifactbundle");
        create_fake_darwin_sdk_fixture(&sdk_root);

        let sim_plat = sdk_root.join("Developer/Platforms/iPhoneSimulator.platform");
        let sim_plist_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>DefaultProperties</key>\n\t<dict>\n\t\t<key>SDKROOT</key>\n\t\t<string>iphonesimulator</string>\n\t</dict>\n\t<key>Name</key>\n\t<string>iphonesimulator</string>\n</dict>\n</plist>\n";
        fs::create_dir_all(sim_plat.join("Developer/usr/bin")).unwrap();
        fs::write(sim_plat.join("Info.plist"), sim_plist_xml).unwrap();

        let overlay =
            prepare_darwin_platform_overlay(&build_root, &sdk_root, &tools_dir, None, None)
                .unwrap()
                .unwrap();

        assert_eq!(
            read_default_ldflags(&overlay.join("iPhoneOS.platform/Info.plist")),
            Some(vec![
                "$(inherited)".to_owned(),
                "-Xlinker".to_owned(),
                "-platform_version".to_owned(),
                "-Xlinker".to_owned(),
                "ios".to_owned(),
                "-Xlinker".to_owned(),
                "$(IPHONEOS_DEPLOYMENT_TARGET)".to_owned(),
                "-Xlinker".to_owned(),
                "$(SDK_VERSION)".to_owned(),
            ])
        );
        assert_eq!(
            read_default_ldflags(&overlay.join("iPhoneSimulator.platform/Info.plist")),
            Some(vec![
                "$(inherited)".to_owned(),
                "-Xlinker".to_owned(),
                "-platform_version".to_owned(),
                "-Xlinker".to_owned(),
                "ios-simulator".to_owned(),
                "-Xlinker".to_owned(),
                "$(IPHONEOS_DEPLOYMENT_TARGET)".to_owned(),
                "-Xlinker".to_owned(),
                "$(SDK_VERSION)".to_owned(),
            ])
        );
        assert_eq!(
            read_default_ldflags(&overlay.join("MacOSX.platform/Info.plist")),
            None
        );
        assert_eq!(
            fs::read_to_string(sim_plat.join("Info.plist")).unwrap(),
            sim_plist_xml
        );
    }

    #[cfg(unix)]
    fn seed_xtool_tmp_fixture(root: &Path) -> PathBuf {
        let xtmp = root.join("xtool/.xtool-tmp");
        fs::create_dir_all(&xtmp).unwrap();
        fs::write(xtmp.join("Package.swift"), "// swift-tools-version: 6.0\n").unwrap();
        fs::write(root.join("Package.resolved"), r#"{"version":3}"#).unwrap();
        xtmp
    }

    #[cfg(unix)]
    #[test]
    fn swift_wrapper_syncs_package_resolved_into_xtool_tmp_safely() {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        let dir = TempDir::new().unwrap();
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let mock_swift = dir.path().join("mock-swift");
        let log_file = dir.path().join("swift-args.log");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n",
            shell_single_quote(&log_file.to_string_lossy())
        );
        fs::write(&mock_swift, body).unwrap();
        make_executable(&mock_swift).unwrap();

        let opts = SwiftToolPathOptions {
            swift_bin: &mock_swift,
            existing_path: "/usr/bin",
            xdev_exe: None,
            darwin_sdk_root: None,
            swift_cpp_include: None,
            swift_objc_guard_dir: None,
            wrapper_subdir: SWIFT_WRAPPER_SHIM_SUBDIR,
            cache_base: None,
        };
        let wrapper_dir =
            write_swift_wrapper_shims(&build_root, "/usr/bin", &opts, None, None).unwrap();

        crate::test_support::prepare_generated_shim(&wrapper_dir.join("swift")).unwrap();
        crate::test_support::prepare_generated_shim(&wrapper_dir.join("swift-build")).unwrap();
        let xtmp1 = seed_xtool_tmp_fixture(&dir.path().join("app1"));
        assert!(
            Command::new(wrapper_dir.join("swift"))
                .args(["build", "--package-path"])
                .arg(&xtmp1)
                .arg("--disable-automatic-resolution")
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            fs::read_to_string(xtmp1.join("Package.resolved")).unwrap(),
            r#"{"version":3}"#
        );

        let xtmp2 = seed_xtool_tmp_fixture(&dir.path().join("app2"));
        assert!(
            Command::new(wrapper_dir.join("swift-build"))
                .current_dir(&xtmp2)
                .arg("--disable-automatic-resolution")
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            fs::read_to_string(xtmp2.join("Package.resolved")).unwrap(),
            r#"{"version":3}"#
        );

        let xtmp3 = seed_xtool_tmp_fixture(&dir.path().join("app3"));
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "keep-me").unwrap();
        symlink(&outside, xtmp3.join("Package.resolved")).unwrap();
        assert!(
            Command::new(wrapper_dir.join("swift"))
                .args(["build", "--package-path"])
                .arg(&xtmp3)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep-me");
        let logged = fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("--disable-automatic-resolution"));
        assert!(logged.contains(&format!("build --package-path {}", xtmp1.display())));
    }

    #[test]
    fn swift_wrapper_injects_objc_guard_dir_via_xcc_only() {
        let dir = TempDir::new().unwrap();
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let mock_swift = dir.path().join("swift");
        fs::write(&mock_swift, "#!/bin/sh\n").unwrap();
        let guard_dir = dir.path().join("objc-guards");
        fs::create_dir_all(&guard_dir).unwrap();

        let opts = SwiftToolPathOptions {
            swift_bin: &mock_swift,
            existing_path: "/usr/bin",
            xdev_exe: None,
            darwin_sdk_root: None,
            swift_cpp_include: None,
            swift_objc_guard_dir: Some(&guard_dir),
            wrapper_subdir: "objc-guard-test",
            cache_base: None,
        };
        let path_env = build_swift_tool_path_with_options(&build_root, &opts).unwrap();
        let wrapper_dir = build_root.path().join("shims/objc-guard-test");
        assert!(path_env.starts_with(&wrapper_dir.display().to_string()));

        let quoted_guard = shell_single_quote(&format!("-I{}", guard_dir.display()));
        let expected_xcc = format!("-Xcc {quoted_guard}");
        let unexpected_cxx = format!("-Xcxx {quoted_guard}");
        let unexpected_swiftc = format!("-Xswiftc {quoted_guard}");

        for bin_name in ["swift", "swift-build"] {
            let script = fs::read_to_string(wrapper_dir.join(bin_name)).unwrap();
            assert!(script.contains(&expected_xcc));
            assert!(!script.contains(&unexpected_cxx));
            assert!(!script.contains(&unexpected_swiftc));
        }
    }

    #[cfg(unix)]
    fn write_compat_sdk_fixture(sdk_root: &Path) {
        let uikit = sdk_root.join(
            "Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk/System/Library/Frameworks/UIKit.framework/Modules/UIKit.swiftmodule",
        );
        fs::create_dir_all(&uikit).unwrap();
        fs::write(
            sdk_root.join(
                "Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk/SDKSettings.json",
            ),
            r#"{"Version":"26.5"}"#,
        )
        .unwrap();
        fs::write(
            uikit.join("arm64e-apple-ios.swiftinterface"),
            "// swift-interface-format-version: 1.0\n// swift-compiler-version: Apple Swift version 6.3.2\n",
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn setup_adapt_wrapper_fixture(dir: &Path) -> (PathBuf, PathBuf) {
        let build_root = SafeOutputRoot::open_or_create(&dir.join("build")).unwrap();
        let sdk_root = dir.join("darwin.artifactbundle");
        write_compat_sdk_fixture(&sdk_root);

        let log_file = dir.join("calls.log");
        let mock_xdev = dir.join("mock-xdev");
        fs::write(
            &mock_xdev,
            format!(
                "#!/bin/sh\nprintf 'xdev:%s\\n' \"$*\" >> {}\n",
                shell_single_quote(&log_file.to_string_lossy())
            ),
        )
        .unwrap();
        make_executable(&mock_xdev).unwrap();

        let mock_swift = dir.join("mock-swift");
        fs::write(
            &mock_swift,
            format!(
                "#!/bin/sh\nprintf 'swift:%s\\n' \"$*\" >> {}\n",
                shell_single_quote(&log_file.to_string_lossy())
            ),
        )
        .unwrap();
        make_executable(&mock_swift).unwrap();

        let opts = SwiftToolPathOptions {
            swift_bin: &mock_swift,
            existing_path: "/usr/bin",
            xdev_exe: Some(&mock_xdev),
            darwin_sdk_root: Some(&sdk_root),
            swift_cpp_include: None,
            swift_objc_guard_dir: None,
            wrapper_subdir: "adapt-checkouts-test",
            cache_base: None,
        };
        let path_env = build_swift_tool_path_with_options(&build_root, &opts).unwrap();
        let wrapper_dir = build_root.path().join("shims/adapt-checkouts-test");
        assert!(path_env.starts_with(&wrapper_dir.display().to_string()));
        crate::test_support::prepare_generated_shim(&wrapper_dir.join("swift")).unwrap();
        crate::test_support::prepare_generated_shim(&wrapper_dir.join("swift-build")).unwrap();
        (wrapper_dir, log_file)
    }

    #[cfg(unix)]
    fn run_logged_shim_call(shim: &Path, log_file: &Path, args: &[&str]) -> Vec<String> {
        fs::write(log_file, "").unwrap();
        assert!(Command::new(shim).args(args).status().unwrap().success());
        fs::read_to_string(log_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn swift_wrapper_invokes_adapt_sdk_swift_before_swift_build() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let (wrapper_dir, log_file) = setup_adapt_wrapper_fixture(dir.path());
        let app1 = dir.path().join("app1");
        let xtmp1 = seed_xtool_tmp_fixture(&app1);
        let checkouts1 = app1.join(".build/checkouts");
        fs::create_dir_all(&checkouts1).unwrap();

        let app1_str = app1.to_str().unwrap();
        let xtmp1_str = xtmp1.to_str().unwrap();
        let build1_str = app1.join(".build").to_str().unwrap().to_owned();

        let resolve_lines = run_logged_shim_call(
            &wrapper_dir.join("swift"),
            &log_file,
            &["package", "resolve", "--package-path", app1_str],
        );
        assert_eq!(resolve_lines.len(), 1);
        assert!(resolve_lines[0].starts_with("swift:package resolve"));

        let build_lines = run_logged_shim_call(
            &wrapper_dir.join("swift"),
            &log_file,
            &[
                "build",
                "--package-path",
                xtmp1_str,
                "--scratch-path",
                &build1_str,
            ],
        );
        assert_eq!(build_lines.len(), 2);
        assert_eq!(
            build_lines.first().map(String::as_str),
            Some(
                format!(
                    "xdev:__darwin-tool adapt-sdk-swift --sdk-version 26.5 --sdk-swift-version 6.3 {}",
                    checkouts1.display()
                )
                .as_str()
            )
        );
        assert!(build_lines[1].starts_with("swift:build --package-path "));

        let swift_build_lines = run_logged_shim_call(
            &wrapper_dir.join("swift-build"),
            &log_file,
            &["--package-path", xtmp1_str],
        );
        assert_eq!(swift_build_lines.len(), 2);
        assert!(swift_build_lines[0].contains("adapt-sdk-swift"));
        assert!(swift_build_lines[0].ends_with(&checkouts1.display().to_string()));
        assert!(swift_build_lines[1].starts_with("swift:build --package-path "));

        let app2 = dir.path().join("app2");
        let xtmp2 = seed_xtool_tmp_fixture(&app2);
        fs::create_dir_all(app2.join(".build")).unwrap();
        let outside = dir.path().join("outside-checkouts");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, app2.join(".build/checkouts")).unwrap();
        let symlink_lines = run_logged_shim_call(
            &wrapper_dir.join("swift-build"),
            &log_file,
            &[
                "--package-path",
                xtmp2.to_str().unwrap(),
                "--scratch-path",
                app2.join(".build").to_str().unwrap(),
            ],
        );
        assert_eq!(symlink_lines.len(), 1);
        assert!(symlink_lines[0].starts_with("swift:build --package-path "));
    }

    #[cfg(unix)]
    fn seed_libcxx_sdk_and_host(
        dir: &Path,
        sim_shim: &str,
        ios_shim: &str,
        mac_shim: &str,
        host_shim: &str,
    ) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let sdk_root = dir.join("darwin.artifactbundle");
        create_fake_darwin_sdk_fixture(&sdk_root);
        let sim_plat = sdk_root.join("Developer/Platforms/iPhoneSimulator.platform");
        fs::create_dir_all(sim_plat.join("Developer/usr/bin")).unwrap();
        fs::write(sim_plat.join("Info.plist"), "<plist/>").unwrap();

        let tc_usr = sdk_root.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr");
        let clang_inc = tc_usr.join("lib/clang/21/include");
        fs::create_dir_all(&clang_inc).unwrap();
        fs::write(clang_inc.join("ptrauth.h"), "#define ptrauth_test 1\n").unwrap();

        let tc_swift = tc_usr.join("lib/swift");
        fs::remove_dir_all(tc_swift.join("clang")).unwrap();
        symlink("../clang/21", tc_swift.join("clang")).unwrap();

        for (plat, shim_body) in [
            ("iphonesimulator", sim_shim),
            ("iphoneos", ios_shim),
            ("macosx", mac_shim),
        ] {
            let plat_dir = tc_swift.join(plat);
            fs::create_dir_all(&plat_dir).unwrap();
            fs::write(plat_dir.join("libcxxstdlibshim.h"), shim_body).unwrap();
            fs::write(
                plat_dir.join("libcxxshim.modulemap"),
                "module CxxStdlibShim { header \"libcxxstdlibshim.h\" }\n",
            )
            .unwrap();
        }

        let host_usr = dir.join("swift-6.4/usr");
        let host_bin = host_usr.join("bin/swift");
        let host_shim_path = host_usr.join("lib/swift/linux/libcxxstdlibshim.h");
        fs::create_dir_all(host_bin.parent().unwrap()).unwrap();
        fs::create_dir_all(host_shim_path.parent().unwrap()).unwrap();
        fs::write(&host_bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&host_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&host_shim_path, host_shim).unwrap();
        (sdk_root, host_bin, host_shim_path)
    }

    #[cfg(unix)]
    #[test]
    fn overlays_libcxx_stdlib_shim_for_older_darwin_sdk_without_mutating_sdk() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let old_shim = "#pragma once\n// swift 6.3 shim\n";
        let newer_shim = "#pragma once\nstruct __SwiftFunctionWrapper {};\n";
        let host_shim = "#pragma once\nstruct __SwiftFunctionWrapper { int host; };\n";
        let (sdk_root, host_bin, _) =
            seed_libcxx_sdk_and_host(dir.path(), old_shim, old_shim, newer_shim, host_shim);

        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let overlay_dev = build_root.path().join("shims/darwin-overlay/Developer");
        fs::create_dir_all(&overlay_dev).unwrap();
        symlink(
            sdk_root.join("Developer/Toolchains"),
            overlay_dev.join("Toolchains"),
        )
        .unwrap();

        prepare_darwin_platform_overlay_for_build(
            &build_root,
            &sdk_root,
            Some(Path::new("/bin/xdev")),
            Some(&host_bin),
            None,
        )
        .unwrap()
        .unwrap();

        let tc_swift = overlay_dev.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift");
        assert!(
            !fs::symlink_metadata(overlay_dev.join("Toolchains"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        for plat in ["iphonesimulator", "iphoneos"] {
            let over_plat = tc_swift.join(plat);
            let shim_file = over_plat.join("libcxxstdlibshim.h");
            assert!(
                !fs::symlink_metadata(&shim_file)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read_to_string(&shim_file).unwrap(), host_shim);
            assert!(
                fs::symlink_metadata(over_plat.join("libcxxshim.modulemap"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        assert!(
            fs::symlink_metadata(tc_swift.join("macosx"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::read_to_string(tc_swift.join("clang/include/ptrauth.h"))
                .unwrap()
                .contains("ptrauth_test")
        );

        let src_swift =
            sdk_root.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift");
        assert_eq!(
            fs::read_to_string(src_swift.join("iphonesimulator/libcxxstdlibshim.h")).unwrap(),
            old_shim
        );
        assert_eq!(
            fs::read_to_string(src_swift.join("iphoneos/libcxxstdlibshim.h")).unwrap(),
            old_shim
        );
    }

    #[cfg(unix)]
    fn is_symlink_path(path: &Path) -> bool {
        fs::symlink_metadata(path).unwrap().file_type().is_symlink()
    }

    #[cfg(unix)]
    #[test]
    fn skips_libcxx_overlay_when_sdk_already_has_wrapper_or_host_lacks_it() {
        let dir = TempDir::new().unwrap();
        let old_shim = "#pragma once\n// swift 6.3 shim\n";
        let sdk_with_wrapper = "#pragma once\nstruct __SwiftFunctionWrapper {};\n";
        let host_with_wrapper = "#pragma once\nstruct __SwiftFunctionWrapper { int host; };\n";
        let (sdk_root, host_bin, host_shim_path) = seed_libcxx_sdk_and_host(
            dir.path(),
            old_shim,
            sdk_with_wrapper,
            sdk_with_wrapper,
            host_with_wrapper,
        );
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let tools_dir =
            prepare_darwin_build_tool_shims(&build_root, Path::new("/bin/xdev")).unwrap();
        let overlay_tc = build_root
            .path()
            .join("shims/darwin-overlay/Developer/Toolchains");
        let fake_exe = Some(Path::new("/bin/xdev"));

        // Host lacks __SwiftFunctionWrapper: Toolchains stays a direct symlink.
        let host_no_wrapper = dir.path().join("host-old-libcxxstdlibshim.h");
        fs::write(&host_no_wrapper, old_shim).unwrap();
        prepare_darwin_platform_overlay(
            &build_root,
            &sdk_root,
            &tools_dir,
            fake_exe,
            Some(&host_no_wrapper),
        )
        .unwrap();
        assert!(is_symlink_path(&overlay_tc));

        // Materialize overlay with host wrapper, then transition back to no-wrapper -> reverts to symlink.
        prepare_darwin_platform_overlay_for_build(
            &build_root,
            &sdk_root,
            fake_exe,
            Some(&host_bin),
            None,
        )
        .unwrap();
        assert!(!is_symlink_path(&overlay_tc));
        prepare_darwin_platform_overlay(&build_root, &sdk_root, &tools_dir, fake_exe, None)
            .unwrap();
        assert!(is_symlink_path(&overlay_tc));

        // SDK already has __SwiftFunctionWrapper in all platforms: stays a direct symlink.
        let sim_shim = sdk_root.join(
            "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/iphonesimulator/libcxxstdlibshim.h",
        );
        fs::write(sim_shim, sdk_with_wrapper).unwrap();
        prepare_darwin_platform_overlay(
            &build_root,
            &sdk_root,
            &tools_dir,
            fake_exe,
            Some(&host_shim_path),
        )
        .unwrap();
        assert!(is_symlink_path(&overlay_tc));
    }

    #[cfg(unix)]
    #[test]
    fn finds_host_libcxx_shim_from_swift_cpp_include_for_wrapper_swift() {
        let dir = TempDir::new().unwrap();
        let wrapper_swift = dir.path().join("mise/shims/swift");
        fs::create_dir_all(wrapper_swift.parent().unwrap()).unwrap();
        fs::write(&wrapper_swift, "#!/bin/sh\n").unwrap();

        let cpp_include = dir.path().join("mise/installs/swift/6.4.0/usr/include");
        let shim = dir
            .path()
            .join("mise/installs/swift/6.4.0/usr/lib/swift/linux/libcxxstdlibshim.h");
        fs::create_dir_all(&cpp_include).unwrap();
        fs::create_dir_all(shim.parent().unwrap()).unwrap();
        fs::write(&shim, "struct __SwiftFunctionWrapper {};\n").unwrap();

        let found = find_host_libcxx_stdlib_shim(Some(&wrapper_swift), Some(&cpp_include)).unwrap();
        assert_eq!(found, fs::canonicalize(&shim).unwrap());
    }
}
