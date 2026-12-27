//! Read the five-column Files rowid table only. SQLite file format sections 1.6 and 2.
//! No SQL engine, extensions, journal writes or plaintext database on disk.
use super::keys::{Key, bad};
use crate::error::{DeviceError, Result};
use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::NoPadding};
use std::{fs::File, os::unix::fs::FileExt};

pub(super) type Cipher = cbc::Decryptor<aes::Aes256>;

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (head, tail) = bytes.split_at_checked(len).ok_or_else(bad)?;
    *bytes = tail;
    Ok(head)
}
fn integer(bytes: &[u8]) -> Result<usize> {
    bytes.iter().try_fold(0usize, |n, b| {
        n.checked_mul(256)
            .and_then(|v| v.checked_add(usize::from(*b)))
            .ok_or_else(bad)
    })
}
fn variable(bytes: &mut &[u8]) -> Result<usize> {
    let mut n = 0usize;
    for index in 0..9 {
        let (&byte, rest) = bytes.split_first().ok_or_else(bad)?;
        *bytes = rest;
        let (base, mask) = if index == 8 { (256, 255) } else { (128, 127) };
        n = n
            .checked_mul(base)
            .and_then(|v| v.checked_add(usize::from(byte & mask)))
            .ok_or_else(bad)?;
        if byte < 128 || index == 8 {
            return Ok(n);
        }
    }
    Err(bad())
}
type Row<'a> = [(usize, &'a [u8]); 5];
fn record(payload: &[u8]) -> Result<Row<'_>> {
    let mut bytes = payload;
    let size = variable(&mut bytes)?;
    let used = payload.len().saturating_sub(bytes.len());
    let mut fields = take(&mut bytes, size.checked_sub(used).ok_or_else(bad)?)?;
    let mut result: Row<'_> = [(0, &[]); 5];
    for item in &mut result {
        let ty = variable(&mut fields)?;
        let n = match ty {
            0 | 8 | 9 => 0,
            1..=4 => ty,
            5 => 6,
            6 | 7 => 8,
            10 | 11 => return Err(bad()),
            _ => ty.saturating_sub(12) / 2,
        };
        *item = (ty, take(&mut bytes, n)?);
    }
    if !fields.is_empty() || !bytes.is_empty() {
        return Err(bad());
    }
    Ok(result)
}
struct Database {
    file: File,
    key: Key,
    size: usize,
    pages: usize,
    budget: usize,
}
impl Database {
    fn decrypt(&self, offset: u64, output: &mut [u8]) -> Result<()> {
        let mut iv = [0; 16];
        if offset != 0 {
            self.file
                .read_exact_at(&mut iv, offset.checked_sub(16).ok_or_else(bad)?)
                .map_err(|_| bad())?;
        }
        self.file.read_exact_at(output, offset).map_err(|_| bad())?;
        Cipher::new_from_slices(self.key.as_slice(), &iv)
            .map_err(|_| bad())?
            .decrypt_padded_mut::<NoPadding>(output)
            .map_err(|_| bad())?;
        Ok(())
    }
    fn open(file: File, key: Key) -> Result<Self> {
        let mut db = Self {
            file,
            key,
            size: 0,
            pages: 0,
            budget: 0,
        };
        let mut header = [0; 112];
        db.decrypt(0, &mut header)?;
        if header.get(..16) != Some(b"SQLite format 3\0".as_slice())
            || header.get(20) != Some(&0)
            || integer(header.get(56..60).ok_or_else(bad)?)? != 1
        {
            return Err(bad());
        }
        db.size = match integer(header.get(16..18).ok_or_else(bad)?)? {
            1 => 65536,
            n if n >= 512 && n.is_power_of_two() => n,
            _ => return Err(bad()),
        };
        db.pages = integer(header.get(28..32).ok_or_else(bad)?)?;
        let len =
            usize::try_from(db.file.metadata().map_err(|_| bad())?.len()).map_err(|_| bad())?;
        if db.pages == 0 || db.pages > 16_777_216 || db.pages.checked_mul(db.size) != Some(len) {
            return Err(bad());
        }
        db.budget = db.pages;
        Ok(db)
    }
    fn page(&mut self, id: usize) -> Result<Vec<u8>> {
        if id > self.pages {
            return Err(bad());
        }
        self.budget = self.budget.checked_sub(1).ok_or_else(bad)?;
        let offset = id
            .checked_sub(1)
            .and_then(|n| n.checked_mul(self.size))
            .ok_or_else(bad)?;
        let mut page = vec![0; self.size];
        self.decrypt(offset as u64, &mut page)?;
        Ok(page)
    }
    fn payload(&mut self, mut cell: &[u8]) -> Result<Vec<u8>> {
        let size = variable(&mut cell)?;
        variable(&mut cell)?;
        if size > 4 * 1024 * 1024 {
            return Err(bad());
        }
        let max = self.size.saturating_sub(35);
        if size <= max {
            return Ok(take(&mut cell, size)?.to_vec());
        }
        let min = (self.size.saturating_sub(12) * 32 / 255).saturating_sub(23);
        let candidate = min + (size - min) % (self.size - 4);
        let mut data = take(&mut cell, if candidate <= max { candidate } else { min })?.to_vec();
        let mut next = integer(take(&mut cell, 4)?)?;
        while data.len() < size {
            let page = self.page(next)?;
            let mut bytes = page.as_slice();
            next = integer(take(&mut bytes, 4)?)?;
            data.extend_from_slice(take(
                &mut bytes,
                size.saturating_sub(data.len()).min(self.size - 4),
            )?);
        }
        if next != 0 {
            return Err(bad());
        }
        Ok(data)
    }
    fn scan<T>(
        &mut self,
        root: usize,
        mut select: impl FnMut(Row<'_>) -> Result<Option<T>>,
    ) -> Result<T> {
        let mut pending = vec![(root, 0u8)];
        while let Some((id, depth)) = pending.pop() {
            if depth > 16 || pending.len() > 65_536 {
                return Err(bad());
            }
            let page = self.page(id)?;
            let mut bytes = page
                .get(if id == 1 { 100.. } else { 0.. })
                .ok_or_else(bad)?;
            let header = take(&mut bytes, 8)?;
            let count = integer(header.get(3..5).ok_or_else(bad)?)?;
            let interior = match header.first() {
                Some(5) => true,
                Some(13) => false,
                _ => return Err(bad()),
            };
            if interior {
                pending.push((integer(take(&mut bytes, 4)?)?, depth + 1));
            }
            let pointers = take(&mut bytes, count * 2)?;
            let start = self.size.saturating_sub(bytes.len());
            for pointer in pointers.as_chunks::<2>().0.iter().rev() {
                let offset = integer(pointer)?;
                if offset < start {
                    return Err(bad());
                }
                let mut cell = page.get(offset..).ok_or_else(bad)?;
                if interior {
                    pending.push((integer(take(&mut cell, 4)?)?, depth + 1));
                } else if let Some(value) = select(record(&self.payload(cell)?)?)? {
                    return Ok(value);
                }
            }
        }
        Err(DeviceError::invalid(
            "No matching file in the backup manifest.",
        ))
    }
}
pub(super) fn lookup(file: File, key: Key, domain: &str, path: &str) -> Result<(String, Vec<u8>)> {
    let mut db = Database::open(file, key)?;
    let root = db.scan(1, |[(_, kind), (_, name), (_, table), (ty, root), _]| {
        if kind == b"table" && name == b"Files" && table == name && (1..=4).contains(&ty) {
            return Ok(Some(integer(root)?));
        }
        Ok(None)
    })?;
    db.scan(root, |[(ty, id), (ds, d), (ps, p), _, (blob, data)]| {
        if d != domain.as_bytes() || p != path.as_bytes() {
            return Ok(None);
        }
        if ds < 13
            || ps < 13
            || ds.is_multiple_of(2)
            || ps.is_multiple_of(2)
            || ty != 93
            || !id.iter().all(u8::is_ascii_hexdigit)
            || blob < 12
            || !blob.is_multiple_of(2)
        {
            return Err(bad());
        }
        Ok(Some((
            std::str::from_utf8(id).map_err(|_| bad())?.to_owned(),
            data.to_vec(),
        )))
    })
}
