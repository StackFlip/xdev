//! GitHub Actions release version outputs and the combined download manifest.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{package::digest, regular, write, write_json};
use crate::{Host, Result, TaskError};

pub(super) const KEYS: [&str; 4] = [
    "linux-x86_64",
    "linux-aarch64",
    "macos-x86_64",
    "macos-aarch64",
];
const MANIFEST_BYTES_MAX: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct Manifest {
    workspace: Workspace,
}
#[derive(Deserialize)]
struct Workspace {
    package: Package,
}
#[derive(Deserialize)]
struct Package {
    version: String,
}

pub(super) fn version(host: &Host) -> Result<()> {
    let mut contents = String::new();
    regular(&host.directory.join("Cargo.toml"))?
        .take(MANIFEST_BYTES_MAX + 1)
        .read_to_string(&mut contents)?;
    if contents.len() as u64 > MANIFEST_BYTES_MAX {
        return Err(TaskError::new("Cargo.toml exceeds 1 MiB"));
    }
    let manifest: Manifest = toml::from_str(&contents)
        .map_err(|_| TaskError::new("invalid workspace version in Cargo.toml"))?;
    let workspace = manifest.workspace.package.version;
    let version = select_version(host, &workspace)?;
    let path = host
        .var("GITHUB_OUTPUT")
        .ok_or_else(|| TaskError::new("missing GITHUB_OUTPUT"))?;
    let mut output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(host.directory.join(path))?;
    writeln!(
        output,
        "version={version}\nenforce_version={}",
        version == workspace
    )?;
    Ok(())
}

fn select_version<'a>(host: &'a Host, workspace: &'a str) -> Result<&'a str> {
    let event = host
        .var("GITHUB_EVENT_NAME")
        .ok_or_else(|| TaskError::new("missing GITHUB_EVENT_NAME"))?;
    let version = if event == "workflow_dispatch" {
        host.var("INPUT_VERSION")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(workspace)
    } else {
        let reference = host.var("GITHUB_REF").unwrap_or_default();
        if !reference.starts_with("refs/tags/v") {
            return Err(TaskError::new(format!(
                "unexpected ref for release workflow: {reference:?}"
            )));
        }
        let name = host.var("GITHUB_REF_NAME").unwrap_or_default();
        let tag = name.strip_prefix('v').unwrap_or(name);
        if tag != workspace {
            return Err(TaskError::new(format!(
                "tag version '{tag}' does not match Cargo.toml [workspace.package].version '{workspace}'"
            )));
        }
        tag
    };
    if !valid_version(version) {
        return Err(TaskError::new(format!(
            "invalid release version (expected single-line SemVer): {version:?}"
        )));
    }
    Ok(version)
}

/// Three numbers and at most one suffix, as in `1.2.3-preview.4`. Everything else is refused, because
/// the version becomes part of file names, links and workflow outputs.
fn valid_version(version: &str) -> bool {
    let (numbers, suffix) = version
        .find(['+', '-'])
        .and_then(|at| version.split_at_checked(at))
        .unwrap_or((version, "+x"));
    let parts: Vec<_> = numbers.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        && suffix.len() > 1
        && suffix
            .bytes()
            .skip(1)
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

#[derive(Serialize)]
struct Asset {
    url: String,
    sha256: String,
    bytes: u64,
}

#[derive(Serialize)]
struct Bundle<'a> {
    version: &'a str,
    status: &'static str,
    #[serde(serialize_with = "ordered_assets")]
    assets: Vec<Asset>,
}

// Preserve matrix order in the published JSON independently of map sorting.
fn ordered_assets<S: serde::Serializer>(
    assets: &[Asset],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_map(KEYS.into_iter().zip(assets))
}

pub(super) fn assets(directory: &Path, version: &str) -> Result<()> {
    let mut assets = Vec::new();
    let mut sums = Vec::new();
    for key in KEYS {
        let name = format!("xdev-{key}.tar.gz");
        let path = directory.join(&name);
        if !path.is_file() {
            return Err(TaskError::new(format!(
                "missing release tarball: {}",
                path.display()
            )));
        }
        let (sha256, bytes) = digest(regular(&path)?)?;
        sums.push(format!("{sha256}  {name}\n"));
        assets.push(Asset {
            url: format!("https://releases.stackflip.dev/xdev/{version}/{name}"),
            sha256,
            bytes,
        });
    }
    sums.sort();
    write(&directory.join("SHA256SUMS"), sums.concat().as_bytes())?;
    write_json(
        &directory.join("xdev-release-assets.json"),
        &Bundle {
            version,
            status: "stable",
            assets,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn tags_and_dispatch() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(
            dir.join("Cargo.toml"),
            "[workspace.package]\nversion='1.2.3'",
        )
        .unwrap();
        let output = dir.join("result");
        let mut host = Host {
            directory: dir.into(),
            env: std::collections::BTreeMap::new(),
        };
        for (name, value) in [
            ("GITHUB_EVENT_NAME", "push"),
            ("GITHUB_OUTPUT", "result"),
            ("GITHUB_REF", "refs/heads/main"),
            ("GITHUB_REF_NAME", "v1.2.4"),
        ] {
            host.env.insert(name.into(), value.into());
        }
        assert!(version(&host).unwrap_err().0.contains("unexpected ref"));
        host.env
            .insert("GITHUB_REF".into(), "refs/tags/v1.2.3".into());
        assert!(version(&host).unwrap_err().0.contains("does not match"));
        host.env.insert("GITHUB_REF_NAME".into(), "v1.2.3".into());
        version(&host).unwrap();
        host.env
            .insert("GITHUB_EVENT_NAME".into(), "workflow_dispatch".into());
        version(&host).unwrap();
        for invalid in [
            "v1.0.0",
            "1.2",
            "1.0.0\nextra",
            "1.0.0-π",
            "1.0.0-",
            "1.0.0-a+b",
            "1.0.0 a",
        ] {
            host.env.insert("INPUT_VERSION".into(), invalid.into());
            assert!(
                version(&host)
                    .unwrap_err()
                    .0
                    .contains("invalid release version")
            );
        }
        host.env
            .insert("INPUT_VERSION".into(), " 1.2.4-preview.1 ".into());
        version(&host).unwrap();
        assert_eq!(
            fs::read_to_string(output).unwrap(),
            "version=1.2.3\nenforce_version=true\nversion=1.2.3\nenforce_version=true\nversion=1.2.4-preview.1\nenforce_version=false\n"
        );
    }

    #[test]
    fn hashes_all_assets_in_matrix_order_and_sorts_sums_by_digest() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert!(assets(dir, "1.0.0").is_err());
        let mut lines = Vec::new();
        for key in KEYS {
            let name = format!("xdev-{key}.tar.gz");
            fs::write(dir.join(&name), key).unwrap();
            lines.push(format!("{}  {name}\n", digest(key.as_bytes()).unwrap().0));
        }
        assets(dir, "1.0.0").unwrap();
        lines.sort();
        assert_eq!(
            fs::read_to_string(dir.join("SHA256SUMS")).unwrap(),
            lines.concat()
        );
        let text = fs::read_to_string(dir.join("xdev-release-assets.json")).unwrap();
        assert!(text.ends_with("}\n"));
        let data: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(data["status"], "stable");
        assert_eq!(data["version"], "1.0.0");
        let mut rest = text.as_str();
        for key in KEYS {
            rest = rest.split_once(key).unwrap().1;
            let asset = &data["assets"][key];
            assert_eq!(asset["bytes"], key.len());
            assert_eq!(asset["sha256"], digest(key.as_bytes()).unwrap().0);
            assert_eq!(
                asset["url"],
                format!("https://releases.stackflip.dev/xdev/1.0.0/xdev-{key}.tar.gz")
            );
        }
    }
}
