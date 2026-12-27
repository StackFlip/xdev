//! Host-only discovery. Read xtoolbox's schema-1 index without taking its
//! mutation lock. Never interpret a filename or reference from the index.
use crate::toolchain::EnvSnapshot;
use serde_json::Value;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

const INDEX_MAX: u64 = 16 * 1024 * 1024;

pub(super) fn paths(env: &EnvSnapshot, legacy: bool) -> Vec<PathBuf> {
    let roots = [
        env.xtoolbox_data_dir.clone(),
        env.xtoolbox_home.as_ref().map(|p| p.join("data")),
        env.xdg_data_home.as_ref().map(|p| p.join("xtoolbox")),
        env.home.as_ref().map(|p| p.join(".local/share/xtoolbox")),
    ];
    let mut data = roots.into_iter().flatten();
    if !legacy {
        return data
            .find_map(|root| archive(&root.join("apple")))
            .into_iter()
            .collect();
    }
    env.xtoolbox_darwin_sdk
        .clone()
        .into_iter()
        .chain(data.map(|p| p.join("sdks/darwin.artifactbundle")))
        .chain(
            env.home
                .as_ref()
                .map(|p| p.join(".swiftpm/swift-sdks/darwin.artifactbundle")),
        )
        .map(|p| p.join("Xcode.app"))
        .filter(|p| p.is_dir())
        .collect()
}

fn archive(root: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let index = root.join("index.json");
    if !index.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    let n = File::open(index)
        .ok()?
        .take(INDEX_MAX + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if n as u64 > INDEX_MAX {
        return None;
    }
    let index: Value = serde_json::from_slice(&buf).ok()?;
    let records = index.get("artifacts")?.as_object()?;
    if index.get("schema")?.as_u64()? != 1 || records.len() > 4096 {
        return None;
    }
    let blobs = root.join("blobs/sha256").canonicalize().ok()?;
    if !blobs.starts_with(root) {
        return None;
    }
    records
        .iter()
        .filter_map(|(hash, record)| {
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || record.get("kind")?.as_str()? != "xcode_xip"
                || record.get("sha256")?.as_str()? != hash
            {
                return None;
            }
            let path = blobs.join(hash);
            let meta = path.symlink_metadata().ok()?;
            if !meta.is_file() || meta.len() != record.get("bytes")?.as_u64()? || meta.len() < 28 {
                return None;
            }
            let version = record
                .get("version")
                .and_then(Value::as_str)
                .and_then(version)
                .unwrap_or_default();
            let imported = record
                .get("imported_at_unix")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            Some((version, imported, path))
        })
        .max()
        .map(|(_, _, path)| path)
}

// Versions in the store include suffixes such as 26.6_Universal.
fn version(text: &str) -> Option<Vec<u32>> {
    let prefix = text.split(['_', ' ', '-']).next()?;
    if prefix.len() > 64 {
        return None;
    }
    prefix.split('.').map(|part| part.parse().ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    #[test]
    fn newest_present_xip_and_legacy_bundle_are_independent() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let env = EnvSnapshot {
            xtoolbox_data_dir: Some(base.clone()),
            ..EnvSnapshot::default()
        };
        let root = base.join("apple");
        let blobs = root.join("blobs/sha256");
        fs::create_dir_all(&blobs).unwrap();
        let index = root.join("index.json");
        assert_eq!(paths(&env, false), Vec::<PathBuf>::new());
        fs::write(&index, "{").unwrap();
        assert_eq!(paths(&env, false), Vec::<PathBuf>::new());
        let mut records = serde_json::Map::new();
        for (c, v) in [
            ("a", "26.9"),
            ("b", "26.10_Universal"),
            ("c", "27"),
            ("d", "28"),
        ] {
            let hash = c.repeat(64);
            let kind = if c == "d" {
                "simulator_runtime_dmg"
            } else {
                "xcode_xip"
            };
            records.insert(
                hash.clone(),
                json!({"sha256":hash,"kind":kind,"version":v,"bytes":28}),
            );
            if c != "c" {
                fs::write(blobs.join(hash), [0; 28]).unwrap();
            }
        }
        fs::write(&index, json!({"schema":1,"artifacts":records}).to_string()).unwrap();
        assert_eq!(paths(&env, false), [blobs.join("b".repeat(64))]);
        let latest = blobs.join("b".repeat(64));
        fs::remove_file(&latest).unwrap();
        std::os::unix::fs::symlink(blobs.join("a".repeat(64)), latest).unwrap();
        assert_eq!(paths(&env, false), [blobs.join("a".repeat(64))]);
        let app = base.join("sdks/darwin.artifactbundle/Xcode.app");
        fs::create_dir_all(&app).unwrap();
        assert_eq!(paths(&env, true), [app]);
    }
}
