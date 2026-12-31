//! The resource seal of an app or App Extension bundle: `_CodeSignature/CodeResources`.
//!
//! Lists the bundle's files with their SHA-256 digests, as Xcode's signing step does. iOS checks
//! the seal before it shows a launch storyboard, and shows a black screen without one.
//!
//! Only the current form (`files2`) is written, not the SHA-1 list for systems before OS X 10.9.5.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::Path;

use plist::{Dictionary, Value};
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
    let mut files = BTreeMap::new();
    collect_files(bundle, bundle, executable, 0, &mut files)?;
    let resources = encode_xml_plist(&Value::Dictionary(Dictionary::from_iter([
        ("files2", Value::Dictionary(files.into_iter().collect())),
        ("rules2", Value::Dictionary(rules())),
    ])))?;
    let root = SafeOutputRoot::open_or_create(bundle)?;
    root.write_if_changed(&root.path().join(SEAL_FILE), &resources)?;
    Ok(BundleSeal {
        info_plist: file_digest(&bundle.join(INFO_PLIST))?,
        resources: Sha256::digest(&resources).into(),
    })
}

fn collect_files(
    bundle: &Path,
    dir: &Path,
    executable: &str,
    depth: usize,
    files: &mut BTreeMap<String, Value>,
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
        if name == SEAL_DIR || name == executable || is_omitted(&name) {
            continue;
        }
        let kind = fs::symlink_metadata(&path)
            .map_err(|err| XdevError::io(&path, &err))?
            .file_type();
        if kind.is_dir() {
            collect_files(bundle, &path, executable, depth.saturating_add(1), files)?;
            continue;
        }
        let mut entry = if kind.is_symlink() {
            let target = fs::read_link(&path).map_err(|err| XdevError::io(&path, &err))?;
            Dictionary::from_iter([("symlink", target.to_string_lossy().into_owned())])
        } else {
            Dictionary::from_iter([("hash2", Value::Data(file_digest(&path)?.to_vec()))])
        };
        if is_optional(&name) {
            entry.insert("optional".to_owned(), Value::Boolean(true));
        }
        files.insert(name, Value::Dictionary(entry));
        if files.len() > ENTRIES_MAX {
            return Err(too_large(bundle));
        }
    }
    Ok(())
}

/// Files that [`rules`] leaves out of the list. The signature covers `Info.plist` on its own.
fn is_omitted(name: &str) -> bool {
    name == INFO_PLIST
        || name == "PkgInfo"
        || name == ".DS_Store"
        || name.ends_with("/.DS_Store")
        || name.ends_with(".lproj/locversion.plist")
}

/// Translations may be missing from an installed app, except those in the bundle's `Base.lproj`.
fn is_optional(name: &str) -> bool {
    name.contains(".lproj/") && !name.starts_with("Base.lproj/")
}

/// The rules Xcode writes for iOS apps. A verifier applies them to find files the list lacks.
fn rules() -> Dictionary {
    let weighted = |weight: f64, flag: Option<&str>| {
        let mut rule = Dictionary::new();
        if let Some(flag) = flag {
            rule.insert(flag.to_owned(), Value::Boolean(true));
        }
        rule.insert("weight".to_owned(), Value::Real(weight));
        Value::Dictionary(rule)
    };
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

fn file_digest(path: &Path) -> Result<[u8; 32], XdevError> {
    let mut hasher = Sha256::new();
    File::open(path)
        .and_then(|mut file| io::copy(&mut file, &mut hasher))
        .map_err(|err| XdevError::io(path, &err))?;
    Ok(hasher.finalize().into())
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

    fn listed(bundle: &Path) -> Dictionary {
        let list = Value::from_file(bundle.join(SEAL_FILE)).unwrap();
        list.into_dictionary()
            .unwrap()
            .remove("files2")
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

        let files = listed(app);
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

        let files = listed(&app);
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
