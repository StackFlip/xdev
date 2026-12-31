//! The resource seal of an app or App Extension bundle: `_CodeSignature/CodeResources`.
//!
//! Lists the bundle's files with their digests, as Xcode's signing step does. iOS checks the seal
//! before it shows a launch storyboard, and shows a black screen without one.
//!
//! The current list (`files2`, SHA-256) stands beside one for systems before OS X 10.9.5 (`files`,
//! SHA-1). macOS 26 still refuses a seal without the old one.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::Path;

use plist::{Dictionary, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::error::{ErrorCode, XdevError};
use crate::overlay::SafeOutputRoot;
use crate::plist_util::encode_xml_plist;

const SEAL_DIR: &str = "_CodeSignature";
const SEAL_FILE: &str = "_CodeSignature/CodeResources";
const INFO_PLIST: &str = "Info.plist";
const ENTRIES_MAX: usize = 250_000;
const DEPTH_MAX: usize = 64;

/// The digests that a bundle's signature holds for its `Info.plist` and its resource list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BundleSeal {
    pub(crate) info_plist: [u8; 32],
    pub(crate) resources: [u8; 32],
}

/// Writes the resource list of `bundle`, whose program `executable` holds the signature itself.
///
/// Everything inside `bundle` except that program has to be final. An unchanged list is not
/// written again.
///
/// # Errors
///
/// Returns [`XdevError`] when a file cannot be read, has a name that is not UTF-8, or the bundle
/// holds too many files.
pub(crate) fn seal_bundle(bundle: &Path, executable: &str) -> Result<BundleSeal, XdevError> {
    let mut files = FileLists::default();
    collect_files(bundle, bundle, executable, 0, &mut files)?;
    let resources = encode_xml_plist(&Value::Dictionary(Dictionary::from_iter([
        ("files", Value::Dictionary(files.old.into_iter().collect())),
        (
            "files2",
            Value::Dictionary(files.current.into_iter().collect()),
        ),
        ("rules", Value::Dictionary(old_rules())),
        ("rules2", Value::Dictionary(rules())),
    ])))?;
    let root = SafeOutputRoot::open_or_create(bundle)?;
    root.write_if_changed(&root.path().join(SEAL_FILE), &resources)?;
    Ok(BundleSeal {
        info_plist: file_digests(&bundle.join(INFO_PLIST))?.0,
        resources: Sha256::digest(&resources).into(),
    })
}

/// The entries of `files2` and `files`, by path.
#[derive(Default)]
struct FileLists {
    current: BTreeMap<String, Value>,
    old: BTreeMap<String, Value>,
}

impl FileLists {
    fn add_file(&mut self, name: String, path: &Path) -> Result<(), XdevError> {
        let (sha256, sha1) = file_digests(path)?;
        let is_optional = is_optional(&name);
        let sha1 = Value::Data(sha1.to_vec());
        if is_optional {
            let entry = optional(Dictionary::from_iter([("hash", sha1)]));
            self.old.insert(name.clone(), entry);
        } else if !is_locversion(&name) {
            self.old.insert(name.clone(), sha1);
        }
        if !is_omitted(&name) {
            let entry = Dictionary::from_iter([("hash2", Value::Data(sha256.to_vec()))]);
            let entry = if is_optional {
                optional(entry)
            } else {
                Value::Dictionary(entry)
            };
            self.current.insert(name, entry);
        }
        Ok(())
    }

    /// The old list has no form for a link.
    fn add_symlink(&mut self, name: String, target: String) {
        let entry = Dictionary::from_iter([("symlink", target)]);
        let entry = if is_optional(&name) {
            optional(entry)
        } else {
            Value::Dictionary(entry)
        };
        self.current.insert(name, entry);
    }
}

fn optional(mut entry: Dictionary) -> Value {
    entry.insert("optional".to_owned(), Value::Boolean(true));
    Value::Dictionary(entry)
}

fn collect_files(
    bundle: &Path,
    dir: &Path,
    executable: &str,
    depth: usize,
    files: &mut FileLists,
) -> Result<(), XdevError> {
    if depth > DEPTH_MAX {
        return Err(too_large(bundle));
    }
    for entry in fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))? {
        let path = entry.map_err(|err| XdevError::io(dir, &err))?.path();
        let name = path
            .strip_prefix(bundle)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "cannot sign a file name that is not UTF-8: {}",
                        path.display()
                    ),
                )
            })?
            .to_owned();
        if name == SEAL_DIR || name == executable {
            continue;
        }
        let kind = fs::symlink_metadata(&path)
            .map_err(|err| XdevError::io(&path, &err))?
            .file_type();
        if kind.is_dir() {
            collect_files(bundle, &path, executable, depth.saturating_add(1), files)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&path).map_err(|err| XdevError::io(&path, &err))?;
            files.add_symlink(name, target.to_string_lossy().into_owned());
        } else {
            files.add_file(name, &path)?;
        }
        if files.current.len() > ENTRIES_MAX {
            return Err(too_large(bundle));
        }
    }
    Ok(())
}

fn is_locversion(name: &str) -> bool {
    name.ends_with(".lproj/locversion.plist")
}

/// Files that [`rules`] leaves out of the list. The signature covers `Info.plist` on its own.
fn is_omitted(name: &str) -> bool {
    name == INFO_PLIST
        || name == "PkgInfo"
        || name == ".DS_Store"
        || name.ends_with("/.DS_Store")
        || is_locversion(name)
}

/// Translations may be missing from an installed app, except those in the bundle's `Base.lproj`.
fn is_optional(name: &str) -> bool {
    name.contains(".lproj/") && !name.starts_with("Base.lproj/") && !is_locversion(name)
}

fn weighted(weight: f64, flag: Option<&str>) -> Value {
    let mut rule = Dictionary::new();
    if let Some(flag) = flag {
        rule.insert(flag.to_owned(), Value::Boolean(true));
    }
    rule.insert("weight".to_owned(), Value::Real(weight));
    Value::Dictionary(rule)
}

/// The rules of the old list, as Xcode writes them for iOS apps.
fn old_rules() -> Dictionary {
    Dictionary::from_iter([
        (r"^.*", Value::Boolean(true)),
        (r"^.*\.lproj/", weighted(1000.0, Some("optional"))),
        (
            r"^.*\.lproj/locversion.plist$",
            weighted(1100.0, Some("omit")),
        ),
        (r"^Base\.lproj/", weighted(1010.0, None)),
        (r"^version.plist$", Value::Boolean(true)),
    ])
}

/// The rules Xcode writes for iOS apps. A verifier applies them to find files the list lacks.
fn rules() -> Dictionary {
    Dictionary::from_iter([
        (r".*\.dSYM($|/)", weighted(11.0, None)),
        (r"^(.*/)?\.DS_Store$", weighted(2000.0, Some("omit"))),
        (r"^.*", Value::Boolean(true)),
        (r"^.*\.lproj/", weighted(1000.0, Some("optional"))),
        (
            r"^.*\.lproj/locversion.plist$",
            weighted(1100.0, Some("omit")),
        ),
        (r"^Base\.lproj/", weighted(1010.0, None)),
        (r"^Info\.plist$", weighted(20.0, Some("omit"))),
        (r"^PkgInfo$", weighted(20.0, Some("omit"))),
        (r"^embedded\.provisionprofile$", weighted(20.0, None)),
        (r"^version\.plist$", weighted(20.0, None)),
    ])
}

/// The SHA-256 and the SHA-1 digest of a file.
fn file_digests(path: &Path) -> Result<([u8; 32], [u8; 20]), XdevError> {
    let mut hashers = Hashers(Sha256::new(), Sha1::new());
    File::open(path)
        .and_then(|mut file| io::copy(&mut file, &mut hashers))
        .map_err(|err| XdevError::io(path, &err))?;
    Ok((hashers.0.finalize().into(), hashers.1.finalize().into()))
}

struct Hashers(Sha256, Sha1);

impl io::Write for Hashers {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        self.1.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn too_large(bundle: &Path) -> XdevError {
    XdevError::new(
        ErrorCode::ManifestTooLarge,
        format!("too many files to sign in {}", bundle.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(root: &Path, name: &str, contents: &str) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn listed(bundle: &Path, key: &str) -> Dictionary {
        let list = Value::from_file(bundle.join(SEAL_FILE)).unwrap();
        list.into_dictionary()
            .unwrap()
            .remove(key)
            .and_then(Value::into_dictionary)
            .unwrap()
    }

    #[test]
    fn lists_what_a_mac_lists() {
        let dir = TempDir::new().unwrap();
        let app = dir.path();
        for name in [
            "Demo",
            "Info.plist",
            "PkgInfo",
            ".DS_Store",
            "Assets.car",
            "Base.lproj/Main.nib",
            "de.lproj/Localizable.strings",
            "de.lproj/locversion.plist",
            "_CodeSignature/old",
            "PlugIns/W.appex/Info.plist",
            "PlugIns/W.appex/Demo",
            "PlugIns/W.appex/_CodeSignature/CodeResources",
        ] {
            write(app, name, name);
        }

        let seal = seal_bundle(app, "Demo").unwrap();

        let old = listed(app, "files");
        assert_eq!(
            old.keys().collect::<Vec<_>>(),
            [
                ".DS_Store",
                "Assets.car",
                "Base.lproj/Main.nib",
                "Info.plist",
                "PkgInfo",
                "PlugIns/W.appex/Demo",
                "PlugIns/W.appex/Info.plist",
                "PlugIns/W.appex/_CodeSignature/CodeResources",
                "de.lproj/Localizable.strings",
            ]
        );
        assert_eq!(
            old["Assets.car"].as_data().unwrap(),
            Sha1::digest("Assets.car").as_slice()
        );
        let translation = old["de.lproj/Localizable.strings"].as_dictionary().unwrap();
        assert!(translation.contains_key("hash") && translation.contains_key("optional"));

        let files = listed(app, "files2");
        assert_eq!(
            files.keys().collect::<Vec<_>>(),
            [
                "Assets.car",
                "Base.lproj/Main.nib",
                "PlugIns/W.appex/Demo",
                "PlugIns/W.appex/Info.plist",
                "PlugIns/W.appex/_CodeSignature/CodeResources",
                "de.lproj/Localizable.strings",
            ]
        );
        let entry = |name: &str| files[name].as_dictionary().unwrap();
        assert_eq!(
            entry("Assets.car")["hash2"].as_data().unwrap(),
            Sha256::digest("Assets.car").as_slice()
        );
        assert!(entry("de.lproj/Localizable.strings").contains_key("optional"));
        assert!(!entry("Base.lproj/Main.nib").contains_key("optional"));
        assert_eq!(
            seal.info_plist.as_slice(),
            Sha256::digest("Info.plist").as_slice()
        );
        let list = fs::read(app.join(SEAL_FILE)).unwrap();
        assert_eq!(seal.resources.as_slice(), Sha256::digest(list).as_slice());
    }

    #[test]
    fn the_seal_changes_with_the_files_only() {
        let dir = TempDir::new().unwrap();
        let app = dir.path();
        write(app, "Demo", "program");
        write(app, "Info.plist", "info");
        write(app, "main.jsbundle", "one");
        let first = seal_bundle(app, "Demo").unwrap();
        let written = fs::metadata(app.join(SEAL_FILE))
            .unwrap()
            .modified()
            .unwrap();

        write(app, "Demo", "signed program");
        assert_eq!(seal_bundle(app, "Demo").unwrap(), first);
        assert_eq!(
            fs::metadata(app.join(SEAL_FILE))
                .unwrap()
                .modified()
                .unwrap(),
            written
        );

        write(app, "main.jsbundle", "two");
        let second = seal_bundle(app, "Demo").unwrap();
        assert_ne!(second.resources, first.resources);
        assert_eq!(second.info_plist, first.info_plist);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_listed_by_its_target_and_not_followed() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        write(&app, "Info.plist", "info");
        write(dir.path(), "outside/secret", "secret");
        std::os::unix::fs::symlink("../outside", app.join("link")).unwrap();

        seal_bundle(&app, "Demo").unwrap();

        assert_eq!(
            listed(&app, "files").keys().collect::<Vec<_>>(),
            ["Info.plist"]
        );
        let files = listed(&app, "files2");
        assert_eq!(files.len(), 1);
        let link = files["link"].as_dictionary().unwrap();
        assert_eq!(link["symlink"].as_string(), Some("../outside"));
    }

    #[test]
    fn a_bundle_without_info_plist_is_refused() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "Demo", "program");
        assert!(seal_bundle(dir.path(), "Demo").is_err());
    }
}
