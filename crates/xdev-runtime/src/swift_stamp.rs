//! `SwiftBuild` omits `XCODE_EXTRA_PLATFORM_FOLDERS` from its cached build description.
//! Keep overlay and tool changes visible even if `SwiftBuild` would reuse stale tasks.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::build_common::{is_regular_non_symlink_file, read_bounded_bytes};
use crate::darwin_tools::swift_shim_header;
use crate::swift_sdk_compat::collect_sdk_root_candidates;
use crate::toolchain::{executable, find_in_dirs};

const MAX_SWIFT_WRAPPER_STAMP_BYTES: u64 = 16 * 1024;
const MAX_SEARCH_DIRS: usize = 256;
const MAX_SEARCH_ENTRIES: usize = 200_000;
const BUILD_TOOLS: &[&str] = &[
    "swift",
    "swift-build",
    "swiftc",
    "swift-driver",
    "swift-package",
    "swift-frontend",
    "swift-plugin-server",
    "clang",
    "clang++",
    "ld",
    "ld.lld",
    "lld",
    "ld64.lld",
    "ar",
    "llvm-ar",
    "llvm-lib",
    "dsymutil",
    "actool",
    "ibtool",
    "xcstringstool",
    "cmp",
    "cp",
    "node",
    "git",
    "python",
    "python3",
];

fn hash_path(hash: &mut Sha256, path: &Path) {
    hash.update(path.as_os_str().as_encoded_bytes());
    hash.update([0]);
}

fn hash_file(hash: &mut Sha256, path: &Path) -> Option<()> {
    let resolved = fs::canonicalize(path).ok()?;
    // An unresolved Swiftly proxy can switch toolchains without changing its own file.
    if resolved.ends_with("swiftly") {
        return None;
    }
    hash_path(hash, &resolved);
    let meta = fs::metadata(resolved).ok()?;
    hash.update(meta.len().to_le_bytes());
    hash.update(
        meta.modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
            .to_le_bytes(),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        hash.update(meta.dev().to_le_bytes());
        hash.update(meta.ino().to_le_bytes());
        // xdev reapplies permissions to its generated Darwin shims on each run.
        if !path.parent()?.ends_with("shims/darwin-tools") {
            hash.update(meta.ctime().to_le_bytes());
            hash.update(meta.ctime_nsec().to_le_bytes());
        }
    }
    Some(())
}

fn hash_sdk(hash: &mut Sha256, root: &Path) -> Option<()> {
    hash_path(hash, root);
    let settings = collect_sdk_root_candidates(root)
        .into_iter()
        .map(|sdk| sdk.join("SDKSettings.json"));
    for file in [root.join("swift-sdk.json"), root.join("toolset-swb.json")]
        .into_iter()
        .chain(settings)
    {
        if file.try_exists().ok()? {
            hash_file(hash, &file)?;
        }
    }
    Some(())
}

// Plugins may run any tool, so every directory counts, but its position only matters for names
// that another directory also provides. Missing or empty directories cannot shadow anything.
// Per-shell aliases to the same bin directory (e.g. fnm) contribute the same directory, even if
// yesterday's alias is gone.
fn search_dirs(hash: &mut Sha256, path: &str) -> Option<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let mut resolved = Vec::new();
    let mut sdks = BTreeSet::new();
    for (index, dir) in std::env::split_paths(path).enumerate() {
        if index >= MAX_SEARCH_DIRS || !dir.is_absolute() {
            return None;
        }
        if dir.ends_with("toolset/bin") {
            sdks.insert(dir.parent()?.parent()?.to_path_buf());
        }
        if !dir.try_exists().ok()? || fs::read_dir(&dir).ok()?.next().transpose().ok()?.is_none() {
            continue;
        }
        let real = fs::canonicalize(&dir).ok()?;
        if !resolved.contains(&real) {
            resolved.push(real);
            dirs.push(dir);
        }
    }
    for sdk in &sdks {
        hash_sdk(hash, sdk)?;
    }
    let mut sorted = resolved.clone();
    sorted.sort_unstable();
    for dir in &sorted {
        hash_path(hash, dir);
    }
    hash_shared_tools(hash, &resolved)?;
    Some(dirs)
}

/// Hashes which directory provides each tool that several of the ordered `dirs` contain.
fn hash_shared_tools(hash: &mut Sha256, dirs: &[PathBuf]) -> Option<()> {
    let mut owners: BTreeMap<OsString, Vec<&Path>> = BTreeMap::new();
    let mut entries = 0usize;
    for dir in dirs {
        for entry in fs::read_dir(dir).ok()? {
            entries += 1;
            if entries > MAX_SEARCH_ENTRIES {
                return None;
            }
            owners.entry(entry.ok()?.file_name()).or_default().push(dir);
        }
    }
    hash.update(b"shared\0");
    for (name, dirs) in owners.iter().filter(|(_, dirs)| dirs.len() > 1) {
        let mut tools = dirs
            .iter()
            .map(|dir| dir.join(name))
            .filter(|tool| executable(tool));
        if let (Some(winner), Some(_)) = (tools.next(), tools.next()) {
            hash_path(hash, &winner);
        }
    }
    hash.update([0]);
    Some(())
}

fn hash_wrappers<'a>(hash: &mut Sha256, path: &'a str) -> Option<&'a str> {
    let (first, rest) = path.split_once(':').unwrap_or((path, ""));
    let dir = Path::new(first);
    if !dir.is_absolute() {
        return None;
    }
    let swift = dir.join("swift");
    if !is_regular_non_symlink_file(&swift, MAX_SWIFT_WRAPPER_STAMP_BYTES) {
        return Some(path);
    }
    let script = read_bounded_bytes(&swift, MAX_SWIFT_WRAPPER_STAMP_BYTES).ok()?;
    let header = swift_shim_header(rest);
    let Some(body) = script.strip_prefix(header.as_bytes()) else {
        hash.update(script);
        return Some(path);
    };
    // Only elide the exact export we generated. Resolve the real driver on the
    // exported PATH, not the two scripts which are rewritten when PATH changes.
    let build = dir.join("swift-build");
    if !is_regular_non_symlink_file(&build, MAX_SWIFT_WRAPPER_STAMP_BYTES) {
        return None;
    }
    let build = read_bounded_bytes(&build, MAX_SWIFT_WRAPPER_STAMP_BYTES).ok()?;
    hash_path(hash, dir);
    hash.update(body);
    hash.update([0]);
    hash.update(build.strip_prefix(header.as_bytes())?);
    hash.update([0]);
    Some(rest)
}

fn hash_environment(hash: &mut Sha256, path: &str) -> Option<()> {
    let base = hash_wrappers(hash, path)?;
    let dirs = search_dirs(hash, base)?;
    for &tool in BUILD_TOOLS {
        hash.update(tool);
        hash.update([0]);
        if let Some(file) = find_in_dirs(&dirs, tool) {
            // Cached compiler invocations may retain the original spelling.
            if tool != "node" {
                hash_path(hash, &file);
            }
            hash_file(hash, &file)?;
        }
    }
    Some(())
}

// Relative entries depend on a subprocess's working directory, and a failed probe proves
// nothing. Then only the exact text counts, so state survives while nothing changes at all.
fn hash_text(hash: &mut Sha256, path: &str) {
    hash.update(b"text\0");
    hash.update(path);
    hash.update([0]);
    let Some(dir) = std::env::split_paths(path).next() else {
        return;
    };
    for name in ["swift", "swift-build"] {
        let wrapper = dir.join(name);
        if is_regular_non_symlink_file(&wrapper, MAX_SWIFT_WRAPPER_STAMP_BYTES)
            && let Ok(script) = read_bounded_bytes(&wrapper, MAX_SWIFT_WRAPPER_STAMP_BYTES)
        {
            hash.update(name);
            hash.update([0]);
            hash.update(script);
        }
    }
}

/// Computes a stamp of everything known to affect `SwiftBuild`'s cached build description.
pub(crate) fn compute_xcbuilddata_stamp(
    swift_path: &str,
    cfg: &str,
    triple: Option<&str>,
    platforms: Option<&Path>,
) -> String {
    let mut hash = Sha256::new();
    hash.update(b"xdev-xcbuilddata-v4\0");
    hash.update(cfg);
    hash.update([0]);
    hash.update(triple.unwrap_or("arm64-apple-ios"));
    hash.update([0]);
    hash.update([u8::from(platforms.is_some())]);
    if let Some(overlay) = platforms {
        hash_path(&mut hash, overlay);
    }
    let mut resolved = hash.clone();
    if hash_environment(&mut resolved, swift_path).is_some() {
        hash = resolved;
    } else {
        hash_text(&mut hash, swift_path);
    }
    format!("v4:{:x}\n", hash.finalize())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;
    use crate::test_support::make_executable;

    fn tool(dir: &Path, name: &str) -> std::io::Result<()> {
        let file = dir.join(name);
        fs::write(&file, b"fixture")?;
        make_executable(&file)
    }

    fn stamp(path: &str) -> String {
        let result = compute_xcbuilddata_stamp(path, "debug", None, None);
        assert!(result.starts_with("v4:"));
        result
    }

    #[test]
    fn wrappers_preserve_state_across_missing_empty_and_per_shell_path_entries() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let wrapper = root.join("wrapper");
        let bin = root.join("node's bin");
        fs::create_dir(&wrapper).unwrap();
        fs::create_dir(&bin).unwrap();
        tool(&bin, "node").unwrap();
        symlink(&bin, root.join("a")).unwrap();
        let compute = |suffix: &str, flags: &str| {
            let base = format!("{}/{suffix}", root.display());
            let header = swift_shim_header(&base);
            for name in ["swift", "swift-build"] {
                fs::write(wrapper.join(name), format!("{header}exec swift {flags}")).unwrap();
            }
            stamp(&format!("{}:{base}", wrapper.display()))
        };
        let original = compute("a", "-Xcc -Ione");
        fs::remove_file(root.join("a")).unwrap();
        symlink(&bin, root.join("b")).unwrap();
        let path = format!("b:{}/extra", root.display());
        assert_eq!(original, compute(&path, "-Xcc -Ione"));
        fs::create_dir(root.join("extra")).unwrap();
        assert_eq!(original, compute(&path, "-Xcc -Ione"));
        assert_ne!(original, compute(&path, "-Xcc -Itwo"));
        tool(&root.join("extra"), "custom-plugin").unwrap();
        assert_ne!(original, compute(&path, "-Xcc -Ione"));
    }

    #[test]
    fn resets_on_shadow_update_and_symlink_switch() {
        let tmp = TempDir::new().unwrap();
        let first = tmp.path().join("first");
        let last = tmp.path().join("last");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&last).unwrap();
        tool(&first, "other").unwrap();
        let path = format!("{}:{}", first.display(), last.display());
        for name in ["clang", "ld", "node", "python3", "git", "swiftc"] {
            tool(&last, name).unwrap();
            let original = stamp(&path);
            tool(&first, name).unwrap();
            let shadow = stamp(&path);
            assert_ne!(original, shadow);
            fs::write(first.join(name), b"updated in place").unwrap();
            assert_ne!(shadow, stamp(&path));
        }
        symlink("swiftc", last.join("swift")).unwrap();
        let before = stamp(&path);
        fs::remove_file(last.join("swift")).unwrap();
        symlink("clang", last.join("swift")).unwrap();
        assert_ne!(before, stamp(&path));
        tool(&first, "swiftly").unwrap();
        symlink("swiftly", first.join("swift")).unwrap();
        assert!(hash_environment(&mut Sha256::new(), &path).is_none());
    }

    #[test]
    fn search_order_only_counts_for_tools_that_several_directories_provide() {
        let tmp = TempDir::new().unwrap();
        let [a, b, c] = ["a", "b", "c"].map(|name| tmp.path().join(name));
        for (dir, name) in [(&a, "one"), (&b, "two"), (&c, "clang")] {
            fs::create_dir(dir).unwrap();
            tool(dir, name).unwrap();
        }
        let compute =
            |dirs: &[&PathBuf]| stamp(std::env::join_paths(dirs).unwrap().to_str().unwrap());
        let original = compute(&[&a, &b, &c]);
        assert_eq!(original, compute(&[&c, &b, &a]));
        assert_eq!(original, compute(&[&b, &a, &b, &c, &a]));
        assert_ne!(original, compute(&[&a, &c]));

        // A file that cannot run shadows nothing.
        fs::write(a.join("plugin-tool"), b"notes").unwrap();
        tool(&b, "plugin-tool").unwrap();
        assert_eq!(compute(&[&a, &b, &c]), compute(&[&b, &a, &c]));
        // A tool that xdev does not know still decides the order of its directories.
        tool(&a, "plugin-tool").unwrap();
        let first = compute(&[&a, &b, &c]);
        assert_ne!(first, compute(&[&b, &a, &c]));
        assert_eq!(first, compute(&[&c, &a, &b]));
    }

    #[test]
    fn respects_sdk_overlay_configuration_and_triple() {
        let tmp = TempDir::new().unwrap();
        let bin = tmp.path().join("toolset/bin");
        fs::create_dir_all(&bin).unwrap();
        let path = bin.to_str().unwrap();
        let original = stamp(path);
        assert_ne!(
            original,
            compute_xcbuilddata_stamp(path, "release", None, None)
        );
        assert_ne!(
            original,
            compute_xcbuilddata_stamp(path, "debug", Some("arm64-apple-ios-simulator"), None)
        );
        assert_ne!(
            original,
            compute_xcbuilddata_stamp(path, "debug", None, Some(tmp.path()))
        );
        fs::write(tmp.path().join("toolset-swb.json"), b"{}").unwrap();
        assert_ne!(original, stamp(path));
        let sdk = tmp
            .path()
            .join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
        fs::create_dir_all(&sdk).unwrap();
        let settings = sdk.join("SDKSettings.json");
        fs::write(&settings, b"version one").unwrap();
        let before = stamp(path);
        fs::write(settings, b"version two updated").unwrap();
        assert_ne!(before, stamp(path));
    }

    #[test]
    fn ambiguous_paths_reuse_state_only_while_their_text_and_wrappers_match() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("swift"), b"one").unwrap();
        let trailing = format!("{}:", root.display());
        let relative = format!("{}:bin", root.display());
        let leading = format!(":{}", root.display());
        for path in ["", "relative", &trailing, &relative, &leading] {
            assert!(hash_environment(&mut Sha256::new(), path).is_none());
            let original = stamp(path);
            assert_eq!(original, stamp(path));
            assert_ne!(original, stamp(&format!("{path}:/nonexistent")));
        }
        for path in [&trailing, &relative] {
            fs::write(root.join("swift"), b"one").unwrap();
            let original = stamp(path);
            fs::write(root.join("swift"), b"two").unwrap();
            assert_ne!(original, stamp(path));
        }
    }
}
