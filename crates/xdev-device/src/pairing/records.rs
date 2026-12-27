//! Keep remote identities separate from usbmuxd's lockdown records.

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
    if id.is_empty()
        || id.len() > 80
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(unsafe_path());
    }
    Ok(dir.join(format!("remote_{id}.plist")))
}

fn check(file: &Path) -> Result<()> {
    let meta = file
        .symlink_metadata()
        .map_err(|e| DeviceError::local_io(file, &e))?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o600
        || meta.len() > 65536
    {
        return Err(unsafe_path());
    }
    Ok(())
}

pub(super) fn load(options: &ConnectOptions, id: &str) -> Result<RpPairingFile> {
    let dir = directory(options, false)?;
    let file = path(&dir, id)?;
    check(&file)?;
    let mut bytes = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW)
        .open(&file)
        .and_then(|f| f.take(65537).read_to_end(&mut bytes))
        .map_err(|e| DeviceError::local_io(&file, &e))?;
    if bytes.len() > 65536 {
        return Err(unsafe_path());
    }
    RpPairingFile::from_bytes(&bytes)
        .map_err(|_| DeviceError::new(ErrorCode::NotPaired, "Invalid remote pairing record."))
}

pub(super) fn save(dir: &Path, id: &str, record: &RpPairingFile) -> Result<()> {
    let file = path(dir, id)?;
    if file.symlink_metadata().is_ok() {
        check(&file)?;
    }
    let tmp = dir.join(format!(".{id}.tmp"));
    let mut handle = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| DeviceError::local_io(&tmp, &e))?;
    let result = handle
        .write_all(&record.to_bytes())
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
    check(&file)?;
    fs::remove_file(&file).map_err(|e| DeviceError::local_io(&file, &e))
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
            address: None,
            rsd: None,
            pairing_dir: Some(dir.clone()),
            usbmuxd_socket: fake.path().join("unused"),
            udid: Some("AB".into()),
            label: "test".into(),
            timeout: std::time::Duration::from_secs(1),
        };
        let record = RpPairingFile::generate("test");
        directory(&options, true).unwrap();
        save(&dir, "AB", &record).unwrap();
        assert_eq!(
            load(&options, "AB").unwrap().identifier(),
            record.identifier()
        );
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        let file = path(&dir, "AB").unwrap();
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        delete(&options).unwrap();
        symlink("elsewhere", &file).unwrap();
        assert!(save(&dir, "AB", &record).is_err());
        assert!(delete(&options).is_err());
        assert!(load(&options, "../bad").is_err());
        let link = fake.path().join("link");
        symlink(&dir, &link).unwrap();
        options.pairing_dir = Some(link);
        assert!(directory(&options, true).is_err());
    }
}
