//! Read only the bounded build manifest. No firmware is extracted to the host.
use crate::error::{DeviceError, Result};
use crate::management::wire::parse;
use flate2::read::DeflateDecoder;
use plist::Dictionary;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const MAX: u64 = 16 * 1024 * 1024;
const NAME: &[u8] = b"BuildManifest.plist";
fn bad() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn bytes<const N: usize>(b: &[u8], i: usize) -> io::Result<[u8; N]> {
    b.get(i..i.saturating_add(N))
        .ok_or_else(bad)?
        .try_into()
        .map_err(|_| bad())
}
fn short(b: &[u8], i: usize) -> io::Result<u16> {
    Ok(u16::from_le_bytes(bytes(b, i)?))
}
fn long(b: &[u8], i: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(bytes(b, i)?))
}
fn wide(b: &[u8], i: usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(bytes(b, i)?))
}
fn read_at(file: &mut File, offset: u64, size: u64) -> io::Result<Vec<u8>> {
    if size > MAX {
        return Err(bad());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0; usize::try_from(size).map_err(|_| bad())?];
    file.read_exact(&mut buf)?;
    Ok(buf)
}
fn directory(file: &mut File, len: u64) -> io::Result<(Vec<u8>, u64)> {
    let size = len.min(65577);
    let start = len.checked_sub(size).ok_or_else(bad)?;
    let tail = read_at(file, start, size)?;
    let i = tail
        .windows(4)
        .rposition(|s| s == b"PK\x05\x06")
        .ok_or_else(bad)?;
    let end = tail.get(i..).ok_or_else(bad)?;
    if end.len() != 22usize.saturating_add(usize::from(short(end, 20)?)) || long(end, 4)? != 0 {
        return Err(bad());
    }
    let locator = tail.get(i.saturating_sub(20)..i).ok_or_else(bad)?;
    let (count, size, offset) = if locator.starts_with(b"PK\x06\x07") {
        let record = read_at(file, wide(locator, 8)?, 56)?;
        if !record.starts_with(b"PK\x06\x06") || wide(&record, 16)? != 0 {
            return Err(bad());
        }
        (wide(&record, 32)?, wide(&record, 40)?, wide(&record, 48)?)
    } else {
        (
            u64::from(short(end, 10)?),
            u64::from(long(end, 12)?),
            u64::from(long(end, 16)?),
        )
    };
    if count == 0 || count > 65536 || offset.saturating_add(size) > len {
        return Err(bad());
    }
    Ok((read_at(file, offset, size)?, count))
}
fn offset(entry: &[u8], mut extra: &[u8]) -> io::Result<u64> {
    let pos = long(entry, 42)?;
    if pos != u32::MAX {
        return Ok(u64::from(pos));
    }
    for _ in 0..256 {
        let size = usize::from(short(extra, 2)?);
        if short(extra, 0)? == 1 && size >= 8 {
            return wide(extra, 4);
        }
        extra = extra.get(size.saturating_add(4)..).ok_or_else(bad)?;
    }
    Err(bad())
}
fn extract(file: &mut File, entry: &[u8], extra: &[u8]) -> io::Result<Vec<u8>> {
    let pos = offset(entry, extra)?;
    let local = read_at(file, pos, 30)?;
    if !local.starts_with(b"PK\x03\x04")
        || short(&local, 6)? & 1 != 0
        || short(&local, 8)? != short(entry, 10)?
    {
        return Err(bad());
    }
    let name_size = u64::from(short(&local, 26)?);
    if read_at(file, pos.saturating_add(30), name_size)? != NAME {
        return Err(bad());
    }
    let start = pos
        .saturating_add(30)
        .saturating_add(name_size)
        .saturating_add(u64::from(short(&local, 28)?));
    let packed = read_at(file, start, u64::from(long(entry, 20)?))?;
    let data = match short(entry, 10)? {
        0 => packed,
        8 => {
            let mut buf = Vec::new();
            DeflateDecoder::new(packed.as_slice())
                .take(MAX + 1)
                .read_to_end(&mut buf)?;
            buf
        }
        _ => return Err(bad()),
    };
    let mut crc = flate2::Crc::new();
    crc.update(&data);
    if crc.sum() != long(entry, 16)?
        || data.len() as u64 != u64::from(long(entry, 24)?)
        || data.len() as u64 > MAX
    {
        return Err(bad());
    }
    Ok(data)
}
fn manifest(file: &mut File, len: u64) -> io::Result<Vec<u8>> {
    let (cd, count) = directory(file, len)?;
    let mut entry = cd.as_slice();
    let mut found = None;
    for _ in 0..count {
        if !entry.starts_with(b"PK\x01\x02") {
            return Err(bad());
        }
        let end = 46usize.saturating_add(usize::from(short(entry, 28)?));
        let extra = end.saturating_add(usize::from(short(entry, 30)?));
        let next = extra.saturating_add(usize::from(short(entry, 32)?));
        if entry.get(46..end) == Some(NAME) {
            if found.is_some() {
                return Err(bad());
            }
            found = Some(extract(
                file,
                entry,
                entry.get(end..extra).ok_or_else(bad)?,
            )?);
        }
        entry = entry.get(next..).ok_or_else(bad)?;
    }
    if !entry.is_empty() {
        return Err(bad());
    }
    found.ok_or_else(bad)
}
pub(super) fn read(path: &Path) -> Result<(Dictionary, File)> {
    let mut file = File::open(path).map_err(|e| DeviceError::local_io(path, &e))?;
    let meta = file
        .metadata()
        .map_err(|e| DeviceError::local_io(path, &e))?;
    if !meta.is_file() || meta.len() > 64 * 1024 * 1024 * 1024 {
        return Err(DeviceError::invalid("Use a local IPSW file up to 64 GiB."));
    }
    let bytes = manifest(&mut file, meta.len())
        .map_err(|_| DeviceError::invalid("The IPSW has no valid, unique BuildManifest.plist."))?;
    let plist = parse(&bytes)?
        .into_dictionary()
        .ok_or_else(super::invalid)?;
    Ok((plist, file))
}
pub(super) fn verify(mut file: File, expected: &str) -> Result<()> {
    let fail =
        || DeviceError::invalid("The firmware does not match the published SHA-256 checksum.");
    if expected.len() != 64 {
        return Err(fail());
    }
    file.rewind().map_err(|_| fail())?;
    let mut hash = Sha256::new();
    io::copy(&mut file.take(64 * 1024 * 1024 * 1024 + 1), &mut hash).map_err(|_| fail())?;
    if !expected.eq_ignore_ascii_case(&format!("{:x}", hash.finalize())) {
        return Err(fail());
    }
    Ok(())
}
