//! Read-only HFS+ subset. Scan the linked leaves once instead of following
//! index nodes or implementing HFS Unicode collation. Resolve only exact
//! names below the root Restore folder, never links or resource forks.
use super::archive::{Guard, bad, bytes, check, long, read, short, word};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt as _;
use std::path::Path;

const TREE: u64 = 32 * 1024 * 1024;
const RECORDS: u32 = 65536;
type Overflow = BTreeMap<(u32, u32), [u8; 64]>;
type Catalog = BTreeMap<(u32, String), Entry>;

struct Entry {
    id: u32,
    file: Option<([u8; 80], bool)>,
}
pub(super) struct Volume {
    disk: File,
    block: u32,
    blocks: u32,
    overflow: Overflow,
    catalog: Catalog,
}

impl Volume {
    pub fn open(disk: File, guard: &Guard) -> io::Result<Self> {
        let header = read(&disk, 1024, 512, 512)?;
        if !header.starts_with(b"H+") || short(&header, 2)? != 4 {
            return Err(io::Error::other("expected a bare HFS+ volume"));
        }
        let block = word(&header, 40)?;
        let blocks = word(&header, 44)?;
        check(
            block.is_power_of_two()
                && (512..=1024 * 1024).contains(&block)
                && u64::from(block) * u64::from(blocks) == disk.metadata()?.len(),
        )?;
        let mut volume = Self {
            disk,
            block,
            blocks,
            overflow: Overflow::new(),
            catalog: Catalog::new(),
        };
        // The overflow tree itself must fit in its eight header extents.
        let mut tree = Vec::new();
        volume.copy_fork(3, bytes(&header, 192, 80)?, TREE, &mut tree, guard)?;
        leaves(&tree, guard, |record| {
            overflow_record(&mut volume.overflow, record)
        })?;
        tree.clear();
        volume.copy_fork(4, bytes(&header, 272, 80)?, TREE, &mut tree, guard)?;
        leaves(&tree, guard, |record| {
            catalog_record(&mut volume.catalog, record)
        })?;
        Ok(volume)
    }

    pub fn extract(
        &self,
        name: &Path,
        limit: u64,
        out: &mut File,
        guard: &Guard,
    ) -> io::Result<()> {
        let path = name.to_str().ok_or_else(bad)?;
        check(path.len() <= 4096 && !path.contains('\\') && !path.chars().any(char::is_control))?;
        let mut parent = 2;
        let mut visited = BTreeSet::new();
        let mut parts = std::iter::once("Restore").chain(path.split('/')).peekable();
        for _ in 0..32 {
            let part = parts.next().ok_or_else(bad)?;
            check(!matches!(part, "" | "." | "..") && visited.insert(parent))?;
            let entry = self
                .catalog
                .get(&(parent, part.to_owned()))
                .ok_or_else(bad)?;
            if parts.peek().is_none() {
                let (fork, regular) = entry.file.as_ref().ok_or_else(bad)?;
                if !regular {
                    return Err(io::Error::other(
                        "compressed resource forks and non-regular HFS+ files are unsupported",
                    ));
                }
                return self.copy_fork(entry.id, fork, limit, out, guard);
            }
            check(entry.file.is_none())?;
            parent = entry.id;
        }
        Err(bad())
    }

    fn copy_fork(
        &self,
        id: u32,
        fork: &[u8],
        limit: u64,
        out: &mut dyn Write,
        guard: &Guard,
    ) -> io::Result<()> {
        let mut left = long(fork, 0)?;
        let total = word(fork, 12)?;
        let unit = u64::from(self.block);
        check(
            (1..=limit).contains(&left) && total <= self.blocks && left <= u64::from(total) * unit,
        )?;
        let mut buffer = vec![0; 1024 * 1024];
        let mut logical = 0;
        let mut used = BTreeMap::new();
        let mut extents = bytes(fork, 16, 64)?;
        for _ in 0..4096 {
            guard.check()?;
            let before = logical;
            for extent in extents.as_chunks::<8>().0 {
                let start = word(extent, 0)?;
                let count = word(extent, 4)?;
                if count == 0 {
                    check(start == 0)?;
                    continue;
                }
                let end = start.checked_add(count).ok_or_else(bad)?;
                check(start > 0 && end <= self.blocks && count <= total - logical)?;
                check(
                    used.range(..end)
                        .next_back()
                        .is_none_or(|(_, last)| *last <= start),
                )?;
                used.insert(start, end);
                logical += count;
                let len = left.min(u64::from(count) * unit);
                self.copy_range(u64::from(start) * unit, len, out, &mut buffer, guard)?;
                left -= len;
            }
            if logical == total {
                return check(left == 0);
            }
            check(logical > before)?;
            extents = self.overflow.get(&(id, logical)).ok_or_else(bad)?;
        }
        Err(bad())
    }

    fn copy_range(
        &self,
        mut offset: u64,
        mut len: u64,
        out: &mut dyn Write,
        buf: &mut [u8],
        guard: &Guard,
    ) -> io::Result<()> {
        while len > 0 {
            guard.check()?;
            let n = len.min(buf.len() as u64);
            let chunk = buf
                .get_mut(..usize::try_from(n).map_err(|_| bad())?)
                .ok_or_else(bad)?;
            self.disk.read_exact_at(chunk, offset)?;
            out.write_all(chunk)?;
            len -= n;
            offset += n;
        }
        Ok(())
    }
}

fn overflow_record(map: &mut Overflow, r: &[u8]) -> io::Result<()> {
    check(short(r, 0)? == 10)?;
    if short(r, 2)? == 0 {
        let key = (word(r, 4)?, word(r, 8)?);
        let value = bytes(r, 12, 64)?.try_into().map_err(|_| bad())?;
        check(map.insert(key, value).is_none())?;
    }
    Ok(())
}

fn catalog_record(map: &mut Catalog, r: &[u8]) -> io::Result<()> {
    let len = usize::from(short(r, 6)?);
    check(len <= 255 && usize::from(short(r, 0)?) == 6 + 2 * len)?;
    let value = r.get(8 + 2 * len..).ok_or_else(bad)?;
    let file = match short(value, 0)? {
        3 | 4 => return Ok(()), // folder and file thread records
        1 => None,
        2 => {
            let regular =
                short(value, 42)? & 0o170_000 == 0o100_000 && short(value, 40)? & 0x20 == 0;
            Some((
                bytes(value, 88, 80)?.try_into().map_err(|_| bad())?,
                regular,
            ))
        }
        _ => return Err(bad()),
    };
    let units: Vec<_> = bytes(r, 8, len * 2)?
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_be_bytes)
        .collect();
    let name = String::from_utf16(&units).map_err(|_| bad())?;
    let key = (word(r, 2)?, name);
    let entry = Entry {
        id: word(value, 8)?,
        file,
    };
    check(map.insert(key, entry).is_none())
}

fn leaves(
    tree: &[u8],
    guard: &Guard,
    mut visit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let size = usize::from(short(tree, 32)?);
    let nodes = word(tree, 36)?;
    let mut remaining = word(tree, 20)?;
    let mut next = word(tree, 24)?;
    let last = word(tree, 28)?;
    check(
        short(tree, 8)? == 0x0100
            && size.is_power_of_two()
            && (512..=32768).contains(&size)
            && u64::from(nodes) * size as u64 == tree.len() as u64
            && remaining <= RECORDS,
    )?;
    let mut previous = 0;
    let mut seen = BTreeSet::new();
    for _ in 0..nodes {
        guard.check()?;
        if next == 0 {
            return check(previous == last && remaining == 0);
        }
        check(next < nodes && seen.insert(next))?;
        let node = bytes(tree, usize::try_from(next).map_err(|_| bad())? * size, size)?;
        check(short(node, 8)? == 0xff01 && word(node, 4)? == previous)?;
        previous = next;
        next = word(node, 0)?;
        let count = usize::from(short(node, 10)?);
        check(count > 0 && (count + 1) * 2 <= size - 14)?;
        remaining = remaining
            .checked_sub(u32::try_from(count).map_err(|_| bad())?)
            .ok_or_else(bad)?;
        let table = size - (count + 1) * 2;
        let mut start = usize::from(short(node, size - 2)?);
        check(start == 14)?;
        for i in 0..count {
            let end = usize::from(short(node, size - 4 - 2 * i)?);
            check(end > start && end <= table && end.is_multiple_of(2))?;
            visit(node.get(start..end).ok_or_else(bad)?)?;
            start = end;
        }
    }
    Err(bad())
}
