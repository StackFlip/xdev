//! `MobileBackup2`. Only scripted peers have been exercised, including interrupted uploads.

use crate::error::{DeviceError, ErrorCode, Result};
use crate::management::wire::{Wire, dict, encode};
use crate::session::Session;
use plist::{Dictionary, Value};
use std::io;
use std::path::Path;
use std::time::SystemTime;
use storage::Store;

/// Passwords and backup contents are deliberately absent from debug output.
pub enum Action {
    Create {
        full: bool,
    },
    Incremental,
    Info,
    List,
    Unback,
    Extract {
        domain: String,
        path: String,
    },
    Restore(Dictionary),
    Change {
        old: Option<String>,
        new: Option<String>,
    },
    Cloud(bool),
    Erase,
}
impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Action(..)")
    }
}
fn storage_error(e: &io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::LocalIo,
        format!(
            "Cannot access the backup folder ({e}). Use a private directory (0700) without links."
        ),
    )
}
fn existing(root: &Store, id: &str) -> Result<()> {
    for name in ["Manifest.plist", "Status.plist", "Manifest.db"] {
        let file = root
            .read(&format!("{id}/{name}"))
            .map_err(|e| storage_error(&e))?;
        if file.metadata().map_err(|e| storage_error(&e))?.len() == 0 {
            return Err(DeviceError::invalid("The backup is incomplete."));
        }
    }
    Ok(())
}
fn initialize(root: &Store, id: &str, full: bool, version: &str) -> Result<()> {
    root.mkdir(id).map_err(|e| storage_error(&e))?;
    let manifest = format!("{id}/Manifest.plist");
    match root.read(&manifest) {
        Ok(_) if full => {
            return Err(DeviceError::invalid(
                "Use an empty destination for a new full backup.",
            ));
        }
        Ok(_) => return existing(root, id),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(storage_error(&e)),
    }
    if !root.is_empty(id).map_err(|e| storage_error(&e))? {
        return Err(DeviceError::invalid(
            "Use an empty destination for a new backup.",
        ));
    }
    let date = Value::Date(SystemTime::now().into());
    let info = dict([
        ("Target Identifier", id.into()),
        ("Unique Identifier", id.to_ascii_uppercase().into()),
        ("Product Version", version.into()),
        ("Last Backup Date", date.clone()),
    ]);
    let status = dict([
        ("BackupState", "new".into()),
        ("Date", date),
        ("IsFullBackup", true.into()),
        ("Version", "3.3".into()),
        ("SnapshotState", "finished".into()),
        ("UUID", crate::management::uuid()?.into()),
    ]);
    for (file, value) in [("Info", info), ("Status", status)] {
        root.put(&format!("{id}/{file}.plist"), &encode(&value.into())?)
            .map_err(|e| storage_error(&e))?;
    }
    root.put(&manifest, &[]).map_err(|e| storage_error(&e))
}
fn request(id: &str, action: Action, password: Option<String>) -> Dictionary {
    let mut fields = dict([("TargetIdentifier", id.into())]);
    if matches!(
        action,
        Action::Restore(_) | Action::Info | Action::List | Action::Extract { .. } | Action::Unback
    ) {
        fields.insert("SourceIdentifier".into(), id.into());
    }
    let name = match action {
        Action::Create { .. } | Action::Incremental => "Backup",
        Action::Info => "Info",
        Action::List => "List",
        Action::Erase => "EraseDevice",
        Action::Restore(mut options) => {
            if let Some(secret) = password {
                options.insert("Password".into(), secret.into());
            }
            fields.insert("Options".into(), options.into());
            "Restore"
        }
        Action::Change { old, new } => {
            if let Some(secret) = old {
                fields.insert("OldPassword".into(), secret.into());
            }
            if let Some(secret) = new {
                fields.insert("NewPassword".into(), secret.into());
            }
            "ChangePassword"
        }
        Action::Cloud(state) => {
            fields.insert("CloudBackupState".into(), state.into());
            "EnableCloudBackup"
        }
        Action::Extract { .. } | Action::Unback => {
            if let Some(secret) = password {
                fields.insert("Password".into(), secret.into());
            }
            if let Action::Extract { domain, path } = action {
                fields.insert("DomainName".into(), domain.into());
                fields.insert("RelativePath".into(), path.into());
                "Extract"
            } else {
                "Unback"
            }
        }
    };
    fields.insert("MessageName".into(), name.into());
    fields
}
/// Runs the negotiated operation. A successful final device status is required.
///
/// # Errors
/// Returns errors for storage, sync, protocol or device failures.
pub async fn execute(
    session: &mut Session,
    folder: Option<&Path>,
    action: Action,
    password: Option<String>,
    progress: impl FnMut(f64) -> Result<()>,
) -> Result<Option<Value>> {
    let create = matches!(action, Action::Create { .. } | Action::Incremental);
    let id = session.udid().to_owned();
    let store = folder
        .map(|path| Store::open(path, &id, matches!(action, Action::Create { .. })))
        .transpose()
        .map_err(|e| storage_error(&e))?;
    if let Some(root) = &store {
        if create && root.space().map_err(|e| storage_error(&e))? < 64 * 1024 * 1024 {
            return Err(DeviceError::invalid(
                "Free at least 64 MiB before starting a backup.",
            ));
        }
        if let Action::Create { full } = action {
            initialize(root, &id, full, &session.version().to_string())?;
        } else {
            existing(root, &id)?;
        }
    }
    let mut wire = Wire {
        device: session.raw_service("com.apple.mobilebackup2").await?,
        timeout: session.timeout(),
    };
    link::connect(&mut wire).await?;
    let lock = if create {
        Some(Box::pin(sync::Sync::acquire(session)).await?)
    } else {
        None
    };
    let request = request(&id, action, password);
    let result = Box::pin(link::run(&mut wire, store.as_ref(), request, progress)).await;
    if let Some(sync) = lock {
        sync.finish().await?;
    }
    result
}
mod link {
    //! `DeviceLink` negotiation and framed file transfers, tested against local sockets.
    use super::storage::Store;
    use super::storage_error;
    use crate::error::{DeviceError, ErrorCode, Result};
    use crate::management::wire::{Wire, dict, invalid};
    use plist::{Dictionary, Value};
    use std::io::{self, Read, Write};

    const EMPTY: &str = "___EmptyParameterString___";
    const MAX_FILES: usize = 2_000_000;
    const CHUNK: usize = 64 * 1024;

    fn array(items: Vec<Value>) -> Value {
        Value::Array(items)
    }
    fn field(frame: &[Value], i: usize) -> Result<&Value> {
        frame.get(i).ok_or_else(invalid)
    }
    fn text(frame: &[Value], i: usize) -> Result<&str> {
        field(frame, i)?.as_string().ok_or_else(invalid)
    }
    async fn receive(w: &mut Wire) -> Result<Vec<Value>> {
        w.read()
            .await?
            .into_array()
            .filter(|a| !a.is_empty() && a.len() <= 12)
            .ok_or_else(invalid)
    }
    fn result(frame: &[Value]) -> Result<&Dictionary> {
        if text(frame, 0)? != "DLMessageProcessMessage" {
            return Err(invalid());
        }
        let reply = field(frame, 1)?.as_dictionary().ok_or_else(invalid)?;
        match reply.get("ErrorCode").and_then(Value::as_signed_integer) {
            Some(0) => Ok(reply),
            Some(105) => Err(DeviceError::new(
                ErrorCode::LocalIo,
                "Free more space for the backup.",
            )),
            Some(205) => Err(DeviceError::invalid(
                "The device cannot read this backup. Check its manifest.",
            )),
            Some(_) => Err(DeviceError::new(
                ErrorCode::Rejected,
                "The device rejected the backup request. Check the password and device prompts.",
            )),
            None => Err(invalid()),
        }
    }
    pub(super) async fn connect(w: &mut Wire) -> Result<()> {
        let frame = receive(w).await?;
        if text(&frame, 0)? != "DLMessageVersionExchange" {
            return Err(invalid());
        }
        let major = field(&frame, 1)?
            .as_unsigned_integer()
            .filter(|v| *v <= 400)
            .ok_or_else(invalid)?;
        w.send(&array(vec![
            "DLMessageVersionExchange".into(),
            "DLVersionsOk".into(),
            major.into(),
        ]))
        .await?;
        if text(&receive(w).await?, 0)? != "DLMessageDeviceReady" {
            return Err(invalid());
        }
        let hello = dict([
            ("MessageName", "Hello".into()),
            (
                "SupportedProtocolVersions",
                array(vec![2.0.into(), 2.1.into()]),
            ),
        ]);
        process(w, hello).await?;
        let response = receive(w).await?;
        let version = result(&response)?
            .get("ProtocolVersion")
            .and_then(Value::as_real);
        if !matches!(version, Some(2.0 | 2.1)) {
            return Err(invalid());
        }
        Ok(())
    }
    async fn process(w: &mut Wire, request: Dictionary) -> Result<()> {
        w.send(&array(vec![
            "DLMessageProcessMessage".into(),
            request.into(),
        ]))
        .await
    }
    fn code(e: &io::Error) -> i64 {
        match e.kind() {
            io::ErrorKind::NotFound => -6,
            io::ErrorKind::AlreadyExists => -7,
            io::ErrorKind::NotADirectory => -8,
            io::ErrorKind::IsADirectory => -9,
            io::ErrorKind::StorageFull => -15,
            _ if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => -10,
            _ if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => -11,
            _ => -1,
        }
    }
    async fn status(w: &mut Wire, n: i64, body: Value) -> Result<()> {
        let desc = if n == 0 {
            EMPTY
        } else {
            "Host operation failed"
        };
        w.send(&array(vec![
            "DLMessageStatusResponse".into(),
            n.cast_unsigned().into(),
            desc.into(),
            body,
        ]))
        .await
    }
    fn operation(root: &Store, name: &str, frame: &[Value]) -> io::Result<Value> {
        let bad = || io::Error::from(io::ErrorKind::InvalidInput);
        let item = frame.get(1).ok_or_else(bad)?;
        let path = || item.as_string().ok_or_else(bad);
        match name {
            "DLContentsOfDirectory" => return root.list(path()?),
            "DLMessageCreateDirectory" => root.mkdir(path()?)?,
            "DLMessageMoveFiles" | "DLMessageMoveItems" => {
                for (from, to) in item.as_dictionary().ok_or_else(bad)? {
                    root.rename(from, to.as_string().ok_or_else(bad)?)?;
                }
            }
            "DLMessageCopyItem" => root.copy(
                path()?,
                frame.get(2).and_then(Value::as_string).ok_or_else(bad)?,
            )?,
            "DLMessageRemoveItems" | "DLMessageRemoveFiles" => {
                for entry in item.as_array().ok_or_else(bad)? {
                    if let Err(e) = root.remove(entry.as_string().ok_or_else(bad)?)
                        && e.kind() != io::ErrorKind::NotFound
                    {
                        return Err(e);
                    }
                }
            }
            _ => return Err(bad()),
        }
        Ok(Dictionary::new().into())
    }
    async fn filename(w: &mut Wire) -> Result<String> {
        let len = usize::try_from(w.number().await?).map_err(|_| invalid())?;
        if len > 4096 {
            return Err(invalid());
        }
        String::from_utf8(w.raw(len).await?).map_err(|_| invalid())
    }
    async fn upload(w: &mut Wire, root: &Store) -> Result<()> {
        for _ in 0..MAX_FILES {
            if filename(w).await?.is_empty() {
                return status(w, 0, Dictionary::new().into()).await;
            }
            let name = filename(w).await?;
            let mut out = match root.pending(&name) {
                Ok(out) => out,
                Err(e) => {
                    status(w, code(&e), Dictionary::new().into()).await?;
                    return Err(storage_error(&e));
                }
            };
            let mut done = false;
            for _ in 0..16_777_216 {
                let size = usize::try_from(w.number().await?)
                    .map_err(|_| invalid())?
                    .checked_sub(1)
                    .ok_or_else(invalid)?;
                let kind = w.raw(1).await?;
                match kind.as_slice() {
                    [0] if size == 0 => {
                        done = true;
                        break;
                    }
                    [12] if size > 0 && size <= 16 * 1024 * 1024 => {
                        receive_chunk(w, &mut out.file, size).await?;
                    }
                    [11] => {
                        return Err(DeviceError::new(
                            ErrorCode::Rejected,
                            "The device could not upload a complete file.",
                        ));
                    }
                    _ => return Err(invalid()),
                }
            }
            if !done {
                return Err(invalid());
            }
            out.commit().map_err(|e| storage_error(&e))?;
        }
        Err(invalid())
    }
    async fn block(w: &mut Wire, kind: u8, data: &[u8]) -> Result<()> {
        let size = u32::try_from(data.len().saturating_add(1)).map_err(|_| invalid())?;
        w.write(&size.to_be_bytes()).await?;
        w.write(&[kind]).await?;
        if !data.is_empty() {
            w.write(data).await?;
        }
        Ok(())
    }
    async fn send_file(w: &mut Wire, file: &mut std::fs::File, buf: &mut [u8]) -> Result<()> {
        for _ in 0..=16_777_216 {
            let n = file.read(buf).map_err(|e| storage_error(&e))?;
            if n == 0 {
                return block(w, 0, &[]).await;
            }
            block(w, 12, buf.get(..n).ok_or_else(invalid)?).await?;
        }
        Err(invalid())
    }
    async fn download(w: &mut Wire, root: &Store, files: &[Value]) -> Result<()> {
        let mut errors = Dictionary::new();
        let mut buf = vec![0; CHUNK];
        for path in files {
            let name = path
                .as_string()
                .filter(|s| !s.is_empty() && s.len() <= 4096)
                .ok_or_else(invalid)?;
            w.write(
                &u32::try_from(name.len())
                    .map_err(|_| invalid())?
                    .to_be_bytes(),
            )
            .await?;
            w.write(name.as_bytes()).await?;
            match root.read(name) {
                Ok(mut file) => {
                    send_file(w, &mut file, &mut buf).await?;
                }
                Err(e) => {
                    block(w, 6, b"Cannot open file").await?;
                    errors.insert(
                        name.into(),
                        dict([
                            ("DLFileErrorCode", code(&e).cast_unsigned().into()),
                            ("DLFileErrorString", "Cannot open file".into()),
                        ])
                        .into(),
                    );
                }
            }
        }
        w.write(&0u32.to_be_bytes()).await?;
        status(w, if errors.is_empty() { 0 } else { -13 }, errors.into()).await
    }
    pub(super) async fn run(
        w: &mut Wire,
        root: Option<&Store>,
        request: Dictionary,
        mut progress: impl FnMut(f64) -> Result<()>,
    ) -> Result<Option<Value>> {
        let read_only = matches!(
            request.get("MessageName").and_then(Value::as_string),
            Some("Info" | "List")
        );
        process(w, request).await?;
        for _ in 0..MAX_FILES {
            let frame = receive(w).await?;
            let name = text(&frame, 0)?;
            if name == "DLMessageProcessMessage" {
                let content = result(&frame)?.get("Content").cloned();
                w.send(&array(vec!["DLMessageDisconnect".into(), EMPTY.into()]))
                    .await?;
                return Ok(content);
            }
            let store = root.ok_or_else(invalid)?;
            if read_only
                && !matches!(
                    name,
                    "DLMessageDownloadFiles"
                        | "DLContentsOfDirectory"
                        | "DLMessageGetFreeDiskSpace"
                )
            {
                status(w, -1, Dictionary::new().into()).await?;
                return Err(invalid());
            }
            let idx = if name == "DLMessageUploadFiles" { 2 } else { 3 };
            if let Some(value) = frame
                .get(idx)
                .and_then(Value::as_real)
                .filter(|p| (0.0..=100.0).contains(p))
            {
                progress(value)?;
            }
            match name {
                "DLMessageUploadFiles" => Box::pin(upload(w, store)).await?,
                "DLMessageDownloadFiles" => {
                    Box::pin(download(
                        w,
                        store,
                        field(&frame, 1)?.as_array().ok_or_else(invalid)?,
                    ))
                    .await?;
                }
                "DLMessagePurgeDiskSpace" => status(w, -1, 0.into()).await?,
                "DLMessageGetFreeDiskSpace" => {
                    status(w, 0, store.space().map_err(|e| storage_error(&e))?.into()).await?;
                }
                _ => match operation(store, name, &frame) {
                    Ok(value) => status(w, 0, value).await?,
                    Err(e) => {
                        status(w, code(&e), Dictionary::new().into()).await?;
                        return Err(storage_error(&e));
                    }
                },
            }
        }
        Err(invalid())
    }
    async fn receive_chunk(w: &mut Wire, out: &mut std::fs::File, mut size: usize) -> Result<()> {
        while size > 0 {
            let n = size.min(CHUNK);
            let data = w.raw(n).await?;
            if let Err(e) = out.write_all(&data) {
                status(w, code(&e), Dictionary::new().into()).await?;
                return Err(storage_error(&e));
            }
            size = size.saturating_sub(n);
        }
        Ok(())
    }
}
mod storage {
    //! Resolve each path relative to an open directory. Never follow peer-selected links.
    use crate::management::wire::dict;
    use plist::{Dictionary, Value};
    use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
    use std::fs::{DirBuilder, File};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::Path;

    const FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW);
    const TEMP: &str = ".xdev-upload-part";
    const LIMIT: usize = 16_384;
    pub(super) struct Store {
        dir: File,
        id: String,
    }
    pub(super) struct Pending<'a> {
        parent: File,
        name: &'a str,
        pub(super) file: File,
        committed: bool,
    }

    fn bad() -> io::Error {
        io::ErrorKind::InvalidInput.into()
    }
    fn directory(dir: &File, name: &str, create: bool) -> io::Result<File> {
        if create {
            match fs::mkdirat(dir, name, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(fs::openat(dir, name, FLAGS, Mode::empty())?.into())
    }
    fn check(dir: &File, name: &str) -> io::Result<FileType> {
        let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = FileType::from_raw_mode(stat.st_mode);
        if kind == FileType::Directory || kind == FileType::RegularFile && stat.st_nlink == 1 {
            Ok(kind)
        } else {
            Err(bad())
        }
    }
    fn entries(dir: &File) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_str().map_err(|_| bad())?;
            if matches!(name, "." | "..") {
                continue;
            }
            if names.len() >= LIMIT || matches!(name, "node_modules" | TEMP) {
                return Err(bad());
            }
            names.push(name.to_owned());
        }
        Ok(names)
    }
    impl Store {
        pub(super) fn open(path: &Path, id: &str, create: bool) -> io::Result<Self> {
            if id.is_empty()
                || id.len() > 128
                || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(bad());
            }
            let exists = path.try_exists()?;
            let base = if exists {
                path
            } else {
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
            };
            if path.file_name() == Some("node_modules".as_ref())
                || base.canonicalize()?.iter().any(|s| s == "node_modules")
            {
                return Err(bad());
            }
            if create && !exists {
                DirBuilder::new().mode(0o700).create(path)?;
            }
            let dir: File = fs::open(path, FLAGS, Mode::empty())?.into();
            if dir.metadata()?.mode() & 0o077 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            fs::flock(&dir, fs::FlockOperation::NonBlockingLockExclusive)?;
            Ok(Self {
                dir,
                id: id.to_owned(),
            })
        }
        pub(super) fn space(&self) -> io::Result<u64> {
            let stats = fs::fstatvfs(&self.dir)?;
            Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
        }
        fn components<'a>(&self, path: &'a str) -> io::Result<Vec<&'a str>> {
            if path.len() > 4096 || path.contains(['\\', '\0']) {
                return Err(bad());
            }
            let parts: Vec<_> = path.split('/').collect();
            if parts.len() > 48
                || parts.first() != Some(&self.id.as_str())
                || parts
                    .iter()
                    .any(|s| matches!(*s, "" | "." | ".." | TEMP | "node_modules"))
            {
                return Err(bad());
            }
            Ok(parts)
        }
        fn walk(&self, parts: &[&str], create: bool) -> io::Result<File> {
            let mut dir = self.dir.try_clone()?;
            for part in parts {
                dir = directory(&dir, part, create)?;
            }
            Ok(dir)
        }
        pub(super) fn mkdir(&self, path: &str) -> io::Result<()> {
            self.walk(&self.components(path)?, true)?;
            Ok(())
        }
        pub(super) fn is_empty(&self, path: &str) -> io::Result<bool> {
            let dir = self.walk(&self.components(path)?, false)?;
            Ok(entries(&dir)?.is_empty())
        }
        fn parent<'a>(&self, path: &'a str, create: bool) -> io::Result<(File, &'a str)> {
            let parts = self.components(path)?;
            let (name, parents) = parts.split_last().ok_or_else(bad)?;
            if parents.is_empty() {
                return Err(bad());
            }
            Ok((self.walk(parents, create)?, name))
        }
        pub(super) fn read(&self, path: &str) -> io::Result<File> {
            let (dir, name) = self.parent(path, false)?;
            if check(&dir, name)? != FileType::RegularFile {
                return Err(io::ErrorKind::IsADirectory.into());
            }
            let f: File = fs::openat(
                dir,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )?
            .into();
            let metadata = f.metadata()?;
            if metadata.nlink() != 1 || !metadata.is_file() {
                return Err(bad());
            }
            Ok(f)
        }
        pub(super) fn pending<'a>(&self, path: &'a str) -> io::Result<Pending<'a>> {
            let (parent, name) = self.parent(path, true)?;
            match check(&parent, name) {
                Ok(FileType::RegularFile) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(bad()),
            }
            let file = fs::openat(
                &parent,
                TEMP,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?
            .into();
            Ok(Pending {
                parent,
                name,
                file,
                committed: false,
            })
        }
        pub(super) fn put(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
            let mut tmp = self.pending(path)?;
            tmp.file.write_all(bytes)?;
            tmp.commit()
        }
        pub(super) fn list(&self, path: &str) -> io::Result<Value> {
            let dir = self.walk(&self.components(path)?, false)?;
            let mut result = Dictionary::new();
            for name in entries(&dir)? {
                let kind = check(&dir, &name)?;
                let stat = fs::statat(&dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
                let modified = std::time::UNIX_EPOCH
                    .checked_add(std::time::Duration::from_secs(
                        stat.st_mtime.try_into().map_err(|_| bad())?,
                    ))
                    .ok_or_else(bad)?;
                let ty = if kind == FileType::Directory {
                    "DLFileTypeDirectory"
                } else {
                    "DLFileTypeRegular"
                };
                result.insert(
                    name,
                    dict([
                        ("DLFileType", ty.into()),
                        ("DLFileSize", stat.st_size.into()),
                        ("DLFileModificationDate", Value::Date(modified.into())),
                    ])
                    .into(),
                );
            }
            Ok(result.into())
        }
        pub(super) fn rename(&self, src: &str, dst: &str) -> io::Result<()> {
            let (a, from) = self.parent(src, false)?;
            check(&a, from)?;
            let (b, to) = self.parent(dst, true)?;
            if let Err(e) = check(&b, to)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e);
            }
            fs::renameat(a, from, b, to)?;
            Ok(())
        }
        pub(super) fn copy(&self, src: &str, dst: &str) -> io::Result<()> {
            if Path::new(dst).starts_with(src) || Path::new(src).starts_with(dst) {
                return Err(bad());
            }
            let mut remaining = 100_000;
            self.copy_item(src, dst, &mut remaining)
        }
        fn copy_item(&self, src: &str, dst: &str, remaining: &mut u32) -> io::Result<()> {
            *remaining = remaining.checked_sub(1).ok_or_else(bad)?;
            let (parent, name) = self.parent(src, false)?;
            if check(&parent, name)? == FileType::Directory {
                let dir = directory(&parent, name, false)?;
                self.mkdir(dst)?;
                for child in entries(&dir)? {
                    self.copy_item(
                        &format!("{src}/{child}"),
                        &format!("{dst}/{child}"),
                        remaining,
                    )?;
                }
                return Ok(());
            }
            let mut file = self.read(src)?.take(1 << 40);
            let mut out = self.pending(dst)?;
            let size = file.get_ref().metadata()?.len();
            if size > 1 << 40 || io::copy(&mut file, &mut out.file)? != size {
                return Err(bad());
            }
            out.commit()
        }
        pub(super) fn remove(&self, path: &str) -> io::Result<()> {
            let (dir, name) = self.parent(path, false)?;
            let mut remaining = 100_000;
            remove(&dir, name, 0, &mut remaining)
        }
    }
    fn remove(dir: &File, name: &str, depth: u32, remaining: &mut u32) -> io::Result<()> {
        if depth >= 48 {
            return Err(bad());
        }
        *remaining = remaining.checked_sub(1).ok_or_else(bad)?;
        let mut flags = AtFlags::empty();
        if check(dir, name)? == FileType::Directory {
            let child = directory(dir, name, false)?;
            for entry in entries(&child)? {
                remove(&child, &entry, depth.saturating_add(1), remaining)?;
            }
            flags = AtFlags::REMOVEDIR;
        }
        fs::unlinkat(dir, name, flags)?;
        Ok(())
    }
    impl Pending<'_> {
        pub(super) fn commit(mut self) -> io::Result<()> {
            self.file.sync_all()?;
            fs::renameat(&self.parent, TEMP, &self.parent, self.name)?;
            self.committed = true;
            self.parent.sync_all()
        }
    }
    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            if !self.committed {
                let _cleanup = fs::unlinkat(&self.parent, TEMP, AtFlags::empty());
            }
        }
    }
}
mod sync {
    //! Acquire the AFC sync lock before allowing a backup to change files.
    use crate::error::{DeviceError, ErrorCode, Result};
    use crate::management::wire::{Wire, invalid};
    use crate::session::{Session, within};
    use idevice::notification_proxy::NotificationProxyClient;

    pub(super) struct Sync {
        afc: Wire,
        proxy: NotificationProxyClient,
        fd: u64,
    }
    impl Sync {
        async fn notify(&mut self, name: &str) -> Result<()> {
            within(
                self.afc.timeout,
                self.proxy
                    .post_notification(format!("com.apple.itunes-mobdev.{name}")),
            )
            .await
        }
        // These three operations always return a single 64-bit word.
        async fn afc(&mut self, seq: u64, op: u64, payload: &[u8]) -> Result<u64> {
            let len = 40u64.saturating_add(payload.len() as u64);
            let mut packet = b"CFA6LPAA".to_vec();
            for n in [len, len, seq, op] {
                packet.extend(n.to_le_bytes());
            }
            packet.extend(payload);
            self.afc.write(&packet).await?;
            let data = self.afc.raw(48).await?;
            let word = |start: usize| -> Result<u64> {
                Ok(u64::from_le_bytes(
                    data.get(start..start.saturating_add(8))
                        .ok_or_else(invalid)?
                        .try_into()
                        .map_err(|_| invalid())?,
                ))
            };
            if data.get(..8) != Some(b"CFA6LPAA")
                || word(8)? != 48
                || word(16)? != 48
                || word(24)? != seq
            {
                return Err(invalid());
            }
            match (word(32)?, word(40)?) {
                (14, fd) if op == 13 => Ok(fd),
                (1, 0) if op != 13 => Ok(0),
                _ => Err(DeviceError::new(
                    ErrorCode::Rejected,
                    "Could not obtain the device sync lock. Finish other sync operations and retry.",
                )),
            }
        }
        async fn lock(&mut self, seq: u64, mode: u64) -> Result<()> {
            self.afc(
                seq,
                27,
                &[self.fd.to_le_bytes(), mode.to_le_bytes()].concat(),
            )
            .await?;
            Ok(())
        }
        pub(super) async fn acquire(session: &mut Session) -> Result<Self> {
            let proxy = session.service().await?;
            let afc = Wire {
                device: session.raw_service("com.apple.afc").await?,
                timeout: session.timeout(),
            };
            let mut sync = Self { afc, proxy, fd: 0 };
            sync.notify("syncWillStart").await?;
            let mut path = 2u64.to_le_bytes().to_vec();
            path.extend(b"/com.apple.itunes.lock_sync\0");
            sync.fd = sync.afc(0, 13, &path).await?;
            sync.notify("syncLockRequest").await?;
            sync.lock(1, 6).await?;
            sync.notify("syncDidStart").await?;
            Ok(sync)
        }
        pub(super) async fn finish(mut self) -> Result<()> {
            let unlock = self.lock(2, 12).await;
            let close = self.afc(3, 20, &self.fd.to_le_bytes()).await;
            self.notify("syncDidFinish").await?;
            unlock?;
            close?;
            Ok(())
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use idevice::Idevice;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::net::UnixStream;

    fn pair() -> (Wire, Wire) {
        let (a, b) = UnixStream::pair().unwrap();
        let make = |s| Wire {
            device: Idevice::new(Box::new(s), "test"),
            timeout: Duration::from_secs(3),
        };
        (make(a), make(b))
    }
    fn store() -> (TempDir, Store) {
        let temp = tempfile::tempdir().unwrap();
        let root = Store::open(&temp.path().join("private"), "id", true).unwrap();
        root.mkdir("id").unwrap();
        (temp, root)
    }
    async fn frame(w: &mut Wire, items: Vec<Value>) {
        w.send(&Value::Array(items)).await.unwrap();
    }
    async fn handshake(w: &mut Wire) {
        frame(
            w,
            vec!["DLMessageVersionExchange".into(), 400.into(), 0.into()],
        )
        .await;
        assert_eq!(
            w.read().await.unwrap().as_array().unwrap()[1].as_string(),
            Some("DLVersionsOk")
        );
        frame(w, vec!["DLMessageDeviceReady".into()]).await;
        let hello = w.read().await.unwrap();
        assert_eq!(
            hello.as_array().unwrap()[1].as_dictionary().unwrap()["MessageName"].as_string(),
            Some("Hello")
        );
        frame(
            w,
            vec![
                "DLMessageProcessMessage".into(),
                dict([("ErrorCode", 0.into()), ("ProtocolVersion", 2.1.into())]).into(),
            ],
        )
        .await;
        let cmd = w.read().await.unwrap();
        assert_eq!(
            cmd.as_array().unwrap()[1].as_dictionary().unwrap()["MessageName"].as_string(),
            Some("Backup")
        );
    }
    async fn status(w: &mut Wire, expected: i64) -> Value {
        let frame = w.read().await.unwrap().into_array().unwrap();
        assert_eq!(frame[0].as_string(), Some("DLMessageStatusResponse"));
        assert_eq!(
            frame[1].as_unsigned_integer(),
            Some(expected.cast_unsigned())
        );
        frame[3].clone()
    }
    async fn upload(w: &mut Wire, name: &str) {
        frame(
            w,
            vec!["DLMessageUploadFiles".into(), 0.into(), 45.0.into()],
        )
        .await;
        for path in ["device", name] {
            w.write(&u32::try_from(path.len()).unwrap().to_be_bytes())
                .await
                .unwrap();
            w.write(path.as_bytes()).await.unwrap();
        }
    }
    #[tokio::test]
    async fn negotiated_backup() {
        let (temp, root) = store();
        let (mut w, mut peer) = pair();
        let mut progress = Vec::new();
        let (result, ()) = tokio::join!(
            async {
                link::connect(&mut w).await?;
                link::run(
                    &mut w,
                    Some(&root),
                    request("id", Action::Create { full: true }, None),
                    |p| {
                        progress.push(p);
                        Ok(())
                    },
                )
                .await
            },
            async {
                handshake(&mut peer).await;
                frame(&mut peer, vec!["DLMessageGetFreeDiskSpace".into()]).await;
                assert!(status(&mut peer, 0).await.as_unsigned_integer().unwrap() > 0);
                upload(&mut peer, "id/file").await;
                peer.write(&[0, 0, 0, 4, 12, 1, 2, 3, 0, 0, 0, 1, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                status(&mut peer, 0).await;
                let path = temp.path().join("private/id/file");
                assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
                frame(
                    &mut peer,
                    vec![
                        "DLMessageMoveItems".into(),
                        dict([("id/file", "id/next".into())]).into(),
                    ],
                )
                .await;
                status(&mut peer, 0).await;
                assert!(!path.exists());
                check_download(&mut peer).await;
                frame(
                    &mut peer,
                    vec![
                        "DLMessageRemoveItems".into(),
                        Value::Array(vec!["id/next".into()]),
                    ],
                )
                .await;
                status(&mut peer, 0).await;
                assert!(!temp.path().join("private/id/next").exists());
                frame(
                    &mut peer,
                    vec![
                        "DLMessageProcessMessage".into(),
                        dict([("ErrorCode", 0.into())]).into(),
                    ],
                )
                .await;
                assert_eq!(
                    peer.read().await.unwrap().as_array().unwrap()[0].as_string(),
                    Some("DLMessageDisconnect")
                );
            }
        );
        result.unwrap();
        assert_eq!(progress, vec![45.0]);
    }
    #[tokio::test]
    async fn disconnect_and_hostile_paths() {
        let (temp, root) = store();
        root.put("id/file", b"old").unwrap();
        symlink(temp.path(), temp.path().join("private/id/link")).unwrap();
        for name in [
            "id/file",
            "../escape",
            "id/../escape",
            "id/link/escape",
            "/abs",
            "id//escape",
            "id/./escape",
            "id/\\escape",
        ] {
            let (mut w, mut peer) = pair();
            let (result, ()) = tokio::join!(
                link::run(&mut w, Some(&root), Dictionary::new(), |_| Ok(())),
                async move {
                    peer.read().await.unwrap();
                    upload(&mut peer, name).await;
                    if name == "id/file" {
                        peer.write(&[0, 0, 0, 9, 12, 1]).await.unwrap();
                    } else {
                        let response = peer.read().await.unwrap();
                        assert_ne!(
                            response.as_array().unwrap()[1].as_unsigned_integer(),
                            Some(0)
                        );
                    }
                }
            );
            assert!(result.is_err());
        }
        assert_eq!(
            std::fs::read(temp.path().join("private/id/file")).unwrap(),
            b"old"
        );
        assert!(!temp.path().join("escape").exists());
        assert!(!temp.path().join("private/id/.xdev-upload-part").exists());
        assert!(root.rename("id/file", "id/link/file").is_err());
        assert!(root.remove("id/link").is_err());
    }
    #[tokio::test]
    async fn missing_file_returns_device_link_codes() {
        let (_temp, root) = store();
        let (mut w, mut peer) = pair();
        let (result, ()) = tokio::join!(
            link::run(&mut w, Some(&root), Dictionary::new(), |_| Ok(())),
            async {
                peer.read().await.unwrap();
                frame(
                    &mut peer,
                    vec![
                        "DLMessageDownloadFiles".into(),
                        Value::Array(vec!["id/x".into()]),
                    ],
                )
                .await;
                assert_eq!(
                    peer.raw(8).await.unwrap().get(4..),
                    Some(b"id/x".as_slice())
                );
                let size = peer.number().await.unwrap();
                assert_eq!(peer.raw(size as usize).await.unwrap()[0], 6);
                assert_eq!(peer.number().await.unwrap(), 0);
                let errors = status(&mut peer, -13).await;
                assert_eq!(
                    errors.as_dictionary().unwrap()["id/x"]
                        .as_dictionary()
                        .unwrap()["DLFileErrorCode"]
                        .as_unsigned_integer(),
                    Some((-6i64).cast_unsigned())
                );
                frame(
                    &mut peer,
                    vec![
                        "DLMessageProcessMessage".into(),
                        dict([("ErrorCode", 205.into())]).into(),
                    ],
                )
                .await;
            }
        );
        assert_eq!(result.unwrap_err().code(), ErrorCode::InvalidArgument);
    }
    async fn check_download(peer: &mut Wire) {
        frame(
            peer,
            vec![
                "DLMessageDownloadFiles".into(),
                Value::Array(vec!["id/next".into()]),
            ],
        )
        .await;
        assert_eq!(peer.number().await.unwrap(), 7);
        assert_eq!(peer.raw(7).await.unwrap(), b"id/next");
        assert_eq!(
            peer.raw(17).await.unwrap(),
            [0, 0, 0, 4, 12, 1, 2, 3, 0, 0, 0, 1, 0, 0, 0, 0, 0]
        );
        status(peer, 0).await;
    }
    #[tokio::test]
    async fn info_cannot_mutate_files() {
        let (_dir, root) = store();
        root.put("id/file", b"original").unwrap();
        let (mut client, mut peer) = pair();
        let (result, ()) = tokio::join!(
            link::run(
                &mut client,
                Some(&root),
                request("id", Action::Info, None),
                |_| Ok(())
            ),
            async {
                peer.read().await.unwrap();
                frame(
                    &mut peer,
                    vec![
                        "DLMessageRemoveItems".into(),
                        Value::Array(vec!["id/file".into()]),
                    ],
                )
                .await;
                status(&mut peer, -1).await;
            }
        );
        assert!(result.is_err());
        assert_eq!(root.read("id/file").unwrap().metadata().unwrap().len(), 8);
    }
    #[test]
    fn refuse_hard_links_and_concurrent_writers() {
        let (temp, root) = store();
        let folder = temp.path().join("private");
        assert!(Store::open(&folder, "id", false).is_err());
        let out = temp.path().join("other");
        std::fs::write(&out, b"other").unwrap();
        std::fs::hard_link(&out, folder.join("id/file")).unwrap();
        assert!(root.read("id/file").is_err());
        assert!(root.put("id/file", b"new").is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"other");
    }
    #[test]
    fn restore_password_goes_only_in_options() {
        let restore = request(
            "id",
            Action::Restore(Dictionary::new()),
            Some("sample".into()),
        );
        assert!(!restore.contains_key("Password"));
        assert_eq!(
            restore["Options"].as_dictionary().unwrap()["Password"].as_string(),
            Some("sample")
        );
        let action = Action::Change {
            old: Some("sample".into()),
            new: None,
        };
        assert!(!format!("{action:?}").contains("sample"));
        let change = request("id", action, None);
        assert_eq!(change["OldPassword"].as_string(), Some("sample"));
        assert!(!change.contains_key("NewPassword"));
    }
    #[test]
    fn bounded_directory_copy_and_full_destination_checks() {
        let (_dir, root) = store();
        root.put("id/a/b/file", b"file").unwrap();
        root.copy("id/a", "id/c").unwrap();
        assert_eq!(
            root.read("id/c/b/file").unwrap().metadata().unwrap().len(),
            4
        );
        assert!(root.copy("id/a", "id/a/sub").is_err());
        assert!(initialize(&root, "id", true, "17.0").is_err());
        root.remove("id/c").unwrap();
        assert!(root.read("id/c/b/file").is_err());
    }
    #[tokio::test]
    async fn impossible_file_length_and_wrong_version_are_rejected() {
        let (_dir, root) = store();
        let (mut client, mut peer) = pair();
        frame(
            &mut peer,
            vec!["DLMessageVersionExchange".into(), 401.into(), 0.into()],
        )
        .await;
        assert!(link::connect(&mut client).await.is_err());
        let (result, ()) = tokio::join!(
            link::run(&mut client, Some(&root), Dictionary::new(), |_| Ok(())),
            async {
                peer.read().await.unwrap();
                frame(&mut peer, vec!["DLMessageUploadFiles".into()]).await;
                peer.write(&u32::MAX.to_be_bytes()).await.unwrap();
            }
        );
        assert_eq!(result.unwrap_err().code(), ErrorCode::Protocol);
    }
}
