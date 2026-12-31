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
    id: Option<String>,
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
        match fs::statat(
            &dir,
            format!(".xdev-{id}.incomplete"),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Err(rustix::io::Errno::NOENT) => {}
            Err(e) => return Err(e.into()),
            Ok(_) => {
                return Err(io::Error::other(
                    "An interrupted backup may be incomplete. Use a verified copy or start in a new folder.",
                ));
            }
        }
        Ok(Self {
            dir,
            id: Some(id.to_owned()),
        })
    }
    // A new directory per extraction keeps arbitrary peer paths away from the source.
    pub(super) fn unpacked(&self) -> io::Result<Self> {
        fs::mkdirat(&self.dir, "unpacked", Mode::RWXU)?;
        let dir = directory(&self.dir, "unpacked", false)?;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err(bad());
        }
        Ok(Self { dir, id: None })
    }
    // Keep this outside the namespace being changed by the backup service.
    pub(super) fn mark_incomplete(&self) -> io::Result<()> {
        let id = self.id.as_deref().ok_or_else(bad)?;
        let marker: File = fs::openat(
            &self.dir,
            format!(".xdev-{id}.incomplete"),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?
        .into();
        marker.sync_all()?;
        self.dir.sync_all()
    }
    pub(super) fn mark_complete(&self) -> io::Result<()> {
        let id = self.id.as_deref().ok_or_else(bad)?;
        fs::unlinkat(
            &self.dir,
            format!(".xdev-{id}.incomplete"),
            AtFlags::empty(),
        )?;
        self.dir.sync_all()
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
            || self
                .id
                .as_deref()
                .is_some_and(|id| parts.first() != Some(&id))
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
        if parents.is_empty() && self.id.is_some() {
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
        let mut remaining = 2_000_000;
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
        let mut remaining = 2_000_000;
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
