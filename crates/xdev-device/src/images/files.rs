//! Read only extracted Xcode assets. Never interpret a manifest path outside its bundle.

use std::fs::File;
use std::io::{Read, Seek};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use plist::{Dictionary, Value};
use sha2::{Digest, Sha256, Sha384};

use super::archive::{self, Archive};
use super::{DeviceError, ErrorCode, Options, OsVersion, Result};

const METADATA_MAX: u64 = 16 * 1024 * 1024;
const IMAGE_MAX: u64 = 512 * 1024 * 1024;
const MANIFEST: &str = "BuildManifest.plist";
const LEGACY: &str = "DeveloperDiskImage.dmg";

pub(super) struct Payload {
    file: File,
    stamp: (i64, i64),
    pub size: u64,
}

impl Payload {
    fn open(root: &Path, name: &Path, max: u64) -> Result<Self> {
        if !name
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(invalid());
        }
        let path = root.join(name).canonicalize().map_err(|_| invalid())?;
        if !path.starts_with(root) || !path.is_file() {
            return Err(invalid());
        }
        let file = File::open(path).map_err(|_| invalid())?;
        let metadata = file.metadata().map_err(|_| invalid())?;
        let stamp = (metadata.ctime(), metadata.ctime_nsec());
        let size = metadata.len();
        if !(1..=max).contains(&size) {
            return Err(invalid());
        }
        Ok(Self { file, stamp, size })
    }

    fn unchanged(&self) -> Result<()> {
        let meta = self.file.metadata().map_err(|_| invalid())?;
        if meta.len() != self.size || (meta.ctime(), meta.ctime_nsec()) != self.stamp {
            return Err(DeviceError::invalid(
                "The image changed during preparation. Check image status before retrying with an intact copy.",
            ));
        }
        Ok(())
    }

    pub fn reader(self) -> Result<Reader> {
        self.unchanged()?;
        let file = tokio::fs::File::from_std(self.file.try_clone().map_err(|_| invalid())?);
        Ok(Reader {
            left: self.size,
            source: self,
            file,
        })
    }

    pub fn bytes(mut self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.file
            .by_ref()
            .take(self.size)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid())?;
        if u64::try_from(bytes.len()) != Ok(self.size) {
            return Err(invalid());
        }
        self.unchanged()?;
        Ok(bytes)
    }

    fn verify<D: Digest + std::io::Write>(&mut self, digest: &[u8]) -> Result<()> {
        let mut hasher = D::new();
        let count = std::io::copy(&mut self.file.by_ref().take(self.size), &mut hasher)
            .map_err(|_| invalid())?;
        self.unchanged()?;
        self.file.rewind().map_err(|_| invalid())?;
        if count != self.size || hasher.finalize().as_slice() != digest {
            return Err(DeviceError::invalid(
                "The image files do not match the manifest digest.",
            ));
        }
        Ok(())
    }
}

pub(super) struct Reader {
    left: u64,
    source: Payload,
    file: tokio::fs::File,
}

impl Reader {
    pub async fn next<'a>(&mut self, buffer: &'a mut [u8]) -> Result<Option<&'a [u8]>> {
        use tokio::io::AsyncReadExt as _;
        if self.left == 0 {
            self.source.unchanged()?;
            return Ok(None);
        }
        let n = usize::try_from(self.left)
            .map_err(|_| invalid())?
            .min(buffer.len());
        let chunk = buffer.get_mut(..n).ok_or_else(invalid)?;
        self.file.read_exact(chunk).await.map_err(|_| invalid())?;
        self.left = self
            .left
            .checked_sub(u64::try_from(n).map_err(|_| invalid())?)
            .ok_or_else(invalid)?;
        Ok(Some(chunk))
    }
}

pub(super) fn invalid() -> DeviceError {
    DeviceError::invalid(
        "The developer image is incomplete or invalid. Use an intact Xcode image folder.",
    )
}

pub(super) struct Bundle {
    root: PathBuf,
    name: PathBuf,
    archive: Option<Archive>,
}

impl Bundle {
    pub fn find(
        options: &Options,
        version: OsVersion,
        active: std::sync::Weak<()>,
    ) -> Result<Self> {
        let legacy = version.major() < 17;
        let name = if legacy { LEGACY } else { MANIFEST };
        let roots = [
            options.cache.as_deref(),
            Some(Path::new("/Library/Developer/DeveloperDiskImages")),
            Some(Path::new("/Applications/Xcode.app")),
        ];
        let explicit = options.image.as_deref();
        for path in explicit.into_iter().chain(
            roots
                .into_iter()
                .flatten()
                .chain(options.fallback.iter().map(PathBuf::as_path))
                .filter(|_| explicit.is_none()),
        ) {
            if let Some(bundle) = locate(path, name, version)? {
                return Ok(bundle);
            }
            if !legacy && let Some(container) = archive::locate(path)? {
                let archive = Archive::open(
                    &container,
                    options.progress.clone(),
                    options
                        .staging
                        .as_deref()
                        .unwrap_or_else(|| Path::new("/tmp")),
                    active,
                )?;
                let name = archive.get(Path::new(MANIFEST), METADATA_MAX)?;
                return Ok(Self {
                    root: archive.dir().to_owned(),
                    name,
                    archive: Some(archive),
                });
            }
        }
        let hint = if legacy {
            "Pass --image pointing to your Xcode DeviceSupport folder for this iOS version."
        } else {
            "Pass --image with Xcode.app, Xcode.xip, XcodeSystemResources.pkg, iOS_DDI.dmg or a Restore folder containing BuildManifest.plist."
        };
        Err(DeviceError::new(
            ErrorCode::DeveloperImageMissing,
            format!("Could not find {name}."),
        )
        .with_hint(hint))
    }

    pub fn legacy(&self) -> Result<(Payload, Vec<u8>)> {
        let image = Payload::open(&self.root, &self.name, IMAGE_MAX)?;
        let signature = Payload::open(
            &self.root,
            &self.name.with_extension("dmg.signature"),
            65536,
        )?
        .bytes()?;
        Ok((image, signature))
    }

    pub fn manifest(&self) -> Result<Dictionary> {
        let bytes = Payload::open(&self.root, &self.name, METADATA_MAX)?.bytes()?;
        let manifest: Dictionary = super::decode::dictionary(&bytes).map_err(|_| invalid())?;
        let ids = manifest
            .get("BuildIdentities")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        if !(1..=1024).contains(&ids.len()) {
            return Err(invalid());
        }
        Ok(manifest)
    }

    pub fn payload(&self, identity: &Dictionary, key: &str) -> Result<Payload> {
        let entry = identity
            .get("Manifest")
            .and_then(Value::as_dictionary)
            .and_then(|m| m.get(key))
            .and_then(Value::as_dictionary)
            .ok_or_else(invalid)?;
        let info = entry
            .get("Info")
            .and_then(Value::as_dictionary)
            .ok_or_else(invalid)?;
        let name = info
            .get("Path")
            .and_then(Value::as_string)
            .ok_or_else(invalid)?;
        let limit = if matches!(key, "PersonalizedDMG" | "Cryptex1,GenericDmg") {
            IMAGE_MAX
        } else {
            METADATA_MAX
        };
        let local = match &self.archive {
            Some(archive) => archive.get(Path::new(name), limit)?,
            None => PathBuf::from(name),
        };
        let mut payload = Payload::open(&self.root, &local, limit)?;
        for size in [info.get("Size"), entry.get("Size")].into_iter().flatten() {
            if size.as_unsigned_integer() != Some(payload.size) {
                return Err(invalid());
            }
        }
        match entry.get("Digest").and_then(Value::as_data) {
            Some(data) if data.len() == 48 => payload.verify::<Sha384>(data)?,
            Some(data) if data.len() == 32 => payload.verify::<Sha256>(data)?,
            _ => return Err(invalid()),
        }
        Ok(payload)
    }
}

fn locate(path: &Path, name: &str, version: OsVersion) -> Result<Option<Bundle>> {
    if path.is_file() {
        if path.file_name().is_some_and(|n| n == name) {
            let root = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .canonicalize()
                .map_err(|_| invalid())?;
            return Ok(Some(Bundle {
                root,
                name: name.into(),
                archive: None,
            }));
        }
        return Ok(None);
    }
    let Ok(path) = path.canonicalize() else {
        return Ok(None);
    };
    let mut candidates = vec![PathBuf::new()];
    if version.major() < 17 {
        let short = format!("{}.{}", version.major(), version.minor());
        for base in [
            "",
            "Platforms/iPhoneOS.platform/DeviceSupport",
            "Contents/Developer/Platforms/iPhoneOS.platform/DeviceSupport",
        ] {
            candidates.push(Path::new(base).join(version.to_string()));
            candidates.push(Path::new(base).join(&short));
            if let Some(folder) = version_folder(&path, base, &short)? {
                candidates.push(folder);
            }
        }
    } else {
        for base in [
            "",
            "CoreDevice",
            "CoreDevice/CandidateDDIs",
            "Contents/Resources/CoreDevice/CandidateDDIs",
            "Contents/Developer/Platforms/iPhoneOS.platform/Library/Developer/CoreDevice/CandidateDDIs",
        ] {
            candidates.push(Path::new(base).join("Restore"));
            candidates.push(Path::new(base).join("iOS_DDI/Restore"));
        }
    }
    for folder in candidates {
        if path.join(&folder).join(name).is_file() {
            let root = path.join(folder).canonicalize().map_err(|_| invalid())?;
            if !root.starts_with(&path) {
                return Err(invalid());
            }
            return Ok(Some(Bundle {
                root,
                name: name.into(),
                archive: None,
            }));
        }
    }
    Ok(None)
}

// Xcode also uses folders such as "16.0 (20A362)".
fn version_folder(root: &Path, base: &str, version: &str) -> Result<Option<PathBuf>> {
    let Ok(parent) = root.join(base).canonicalize() else {
        return Ok(None);
    };
    if !parent.starts_with(root) {
        return Err(invalid());
    }
    let Ok(entries) = parent.read_dir() else {
        return Ok(None);
    };
    let prefix = format!("{version} (");
    let mut versions = Vec::new();
    for entry in entries.take(1024).flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|s| s.starts_with(&prefix) && s.ends_with(')'))
        {
            versions.push(Path::new(base).join(name));
        }
    }
    Ok(versions.into_iter().max())
}
