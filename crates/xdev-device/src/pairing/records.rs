//! Keep remote identities separate from usbmuxd's lockdown records.
use super::identity::Peer;

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::ConnectOptions;
use idevice::remote_pairing::RpPairingFile;

#[cfg(target_os = "linux")]
const NOFOLLOW: i32 = 0x20000;
#[cfg(not(target_os = "linux"))]
const NOFOLLOW: i32 = 0x100;

fn unsafe_path() -> DeviceError {
    DeviceError::invalid("Use a private 0700 folder and regular 0600 records without symlinks.")
}

pub(super) struct Directory {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    _handle: File,
}

impl std::ops::Deref for Directory {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

#[cfg(target_os = "linux")]
pub(super) fn directory(options: &ConnectOptions, create: bool) -> Result<Directory> {
    use std::os::fd::AsRawFd as _;
    const DIRECTORY: i32 = 0x10000;
    let path = options
        .pairing_dir
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| DeviceError::invalid("Specify --pairing-dir."))?;
    let mut handle =
        File::open(if path.is_absolute() { "/" } else { "." }).map_err(|_| unsafe_path())?;
    let pinned = |f: &File| PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd()));
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let name = match part {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => name,
            _ => return Err(unsafe_path()),
        };
        let next = pinned(&handle).join(name);
        if create && parts.peek().is_none() {
            match DirBuilder::new().mode(0o700).create(&next) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(DeviceError::local_io(path, &e)),
            }
        }
        handle = OpenOptions::new()
            .read(true)
            .custom_flags(NOFOLLOW | DIRECTORY)
            .open(&next)
            .map_err(|_| unsafe_path())?;
    }
    let meta = handle.metadata().map_err(|_| unsafe_path())?;
    let owner = fs::metadata("/proc/self").map_err(|_| unsafe_path())?.uid();
    if meta.mode() & 0o7777 != 0o700 || meta.uid() != owner {
        return Err(unsafe_path());
    }
    Ok(Directory {
        path: pinned(&handle),
        _handle: handle,
    })
}

#[cfg(not(target_os = "linux"))]
pub(super) fn directory(options: &ConnectOptions, create: bool) -> Result<Directory> {
    let path = options
        .pairing_dir
        .as_deref()
        .ok_or_else(|| DeviceError::invalid("Specify --pairing-dir."))?;
    let path: &Path = &crate::files::resolve_system_links(path);
    let mut current = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            return Err(unsafe_path());
        }
        current.push(component);
        if create && current == path && !current.try_exists().map_err(|_| unsafe_path())? {
            DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|e| DeviceError::local_io(path, &e))?;
        }
        let meta = current
            .symlink_metadata()
            .map_err(|e| DeviceError::local_io(&current, &e))?;
        if !meta.is_dir() || (current == path && meta.mode() & 0o7777 != 0o700) {
            return Err(unsafe_path());
        }
    }
    if current.as_os_str().is_empty() {
        return Err(unsafe_path());
    }
    Ok(Directory { path: current })
}

fn path(dir: &Path, id: &str) -> Result<PathBuf> {
    if id.is_empty() || id.len() > 80 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(unsafe_path());
    }
    Ok(dir.join(format!("remote_{id}.plist")))
}

fn check(file: &Path) -> Result<()> {
    let meta = file
        .symlink_metadata()
        .map_err(|e| DeviceError::local_io(file, &e))?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o7777 != 0o600 || meta.len() > 65536 {
        return Err(unsafe_path());
    }
    Ok(())
}

pub(super) fn load(options: &ConnectOptions, id: &str) -> Result<(RpPairingFile, Peer)> {
    let dir = directory(options, false)?;
    let file = path(&dir, id)?;
    check(&file)?;
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW)
        .open(&file)
        .map_err(|_| unsafe_path())?;
    let meta = input.metadata().map_err(|_| unsafe_path())?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o600
        || meta.uid() != dir.metadata().map_err(|_| unsafe_path())?.uid()
    {
        return Err(unsafe_path());
    }
    input
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(|e| DeviceError::local_io(&file, &e))?;
    if bytes.len() > 65536 {
        return Err(unsafe_path());
    }
    decode(&bytes)
}

pub(super) fn save(dir: &Path, id: &str, record: &RpPairingFile, peer: &Peer) -> Result<()> {
    let file = path(dir, id)?;
    let _lock = lock(dir)?;
    if file.symlink_metadata().is_ok() {
        check(&file)?;
    }
    let tmp = dir.join(format!(".{id}.{}.tmp", super::usb::host_id()?));
    let data = encode(record, peer)?;
    let mut handle = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| DeviceError::local_io(&tmp, &e))?;
    let result = handle
        .write_all(&data)
        .and_then(|()| handle.sync_all())
        .and_then(|()| fs::rename(&tmp, &file))
        .and_then(|()| File::open(dir)?.sync_all());
    if let Err(error) = result {
        drop(fs::remove_file(&tmp));
        return Err(DeviceError::local_io(&file, &error));
    }
    Ok(())
}

/// Deletes only the caller's local remote pairing file.
///
/// # Errors
/// Returns an error if the path is unsafe or the file cannot be removed.
pub fn delete(options: &ConnectOptions) -> Result<()> {
    let id = options
        .udid
        .as_deref()
        .ok_or_else(|| DeviceError::invalid("Specify --udid."))?;
    let dir = directory(options, false)?;
    let file = path(&dir, id)?;
    let _lock = lock(&dir)?;
    check(&file)?;
    fs::remove_file(&file)
        .and_then(|()| File::open(&*dir)?.sync_all())
        .map_err(|e| DeviceError::local_io(&file, &e))
}

pub(super) fn decode(bytes: &[u8]) -> Result<(RpPairingFile, Peer)> {
    let bad = || {
        DeviceError::new(
            ErrorCode::NotPaired,
            "This record lacks a valid device identity. Run pair remote again.",
        )
    };
    let dict: plist::Dictionary = plist::from_bytes(bytes).map_err(|_| bad())?;
    let data = |name: &str| {
        dict.get(name)
            .and_then(plist::Value::as_data)
            .ok_or_else(bad)
    };
    let private =
        ed25519_dalek::SigningKey::from_bytes(data("private_key")?.try_into().map_err(|_| bad())?);
    let public = private.verifying_key();
    if public.as_bytes() != data("public_key")? {
        return Err(bad());
    }
    let identifier = dict
        .get("identifier")
        .and_then(plist::Value::as_string)
        .filter(|s| !s.is_empty() && s.len() <= 80)
        .ok_or_else(bad)?
        .to_owned();
    let id = data("peer_id")?.to_vec();
    let key =
        ed25519_dalek::VerifyingKey::from_bytes(data("peer_key")?.try_into().map_err(|_| bad())?)
            .map_err(|_| bad())?;
    let file = RpPairingFile {
        identifier,
        e_private_key: private,
        e_public_key: public,
        alt_irk: data("alt_irk").ok().map(<[u8]>::to_vec),
    };
    Ok((file, Peer { id, key }))
}
pub(super) fn encode(file: &RpPairingFile, peer: &Peer) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    let mut dict: plist::Dictionary =
        plist::from_bytes(&file.to_bytes()).map_err(|_| unsafe_path())?;
    dict.insert("peer_id".into(), plist::Value::Data(peer.id.clone()));
    dict.insert(
        "peer_key".into(),
        plist::Value::Data(peer.key.to_bytes().to_vec()),
    );
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    plist::to_writer_xml(&mut *bytes, &dict).map_err(|_| unsafe_path())?;
    Ok(bytes)
}

fn lock(dir: &Path) -> Result<File> {
    let file = File::open(dir).map_err(|_| unsafe_path())?;
    file.try_lock().map_err(|_| {
        DeviceError::new(
            ErrorCode::LocalIo,
            "Another operation is updating remote records. Try again.",
        )
    })?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[test]
    fn private_round_trip_and_refuse_links() {
        let fake = tempfile::tempdir().unwrap();
        let dir = fake.path().join("private");
        let mut options = ConnectOptions {
            tunnel_transport: crate::session::TunnelTransport::Tcp,
            address: None,
            rsd: None,
            pairing_dir: Some(dir.clone()),
            usbmuxd_socket: fake.path().join("unused"),
            udid: Some("AB".into()),
            label: "test".into(),
            timeout: std::time::Duration::from_secs(1),
        };
        let record = RpPairingFile::generate("test");
        let peer = Peer {
            id: vec![1],
            key: record.e_public_key,
        };
        directory(&options, true).unwrap();
        save(&dir, "AB", &record, &peer).unwrap();
        assert_eq!(
            load(&options, "AB").unwrap().0.identifier(),
            record.identifier()
        );
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        let file = path(&dir, "AB").unwrap();
        let held = lock(&dir).unwrap();
        assert!(delete(&options).is_err());
        assert!(save(&dir, "AB", &record, &peer).is_err());
        drop(held);
        assert!(decode(&record.to_bytes()).is_err());
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        delete(&options).unwrap();
        symlink("elsewhere", &file).unwrap();
        assert!(save(&dir, "AB", &record, &peer).is_err());
        assert!(delete(&options).is_err());
        assert!(load(&options, "../bad").is_err());
        let link = fake.path().join("link");
        symlink(&dir, &link).unwrap();
        options.pairing_dir = Some(link);
        assert!(directory(&options, true).is_err());
    }
}
