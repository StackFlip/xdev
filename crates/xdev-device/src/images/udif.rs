//! Single whole-disk UDIF. Require consecutive sectors and packed data so
//! no run can reread a range or overwrite an earlier one.
use super::archive::{Guard, bad, bytes, check, inflate, long, read, word};
use super::decode;
use flate2::Crc;
use plist::Value;
use std::fs::File;
use std::io::{self, Write};

const MIB: u64 = 1024 * 1024;
const RUN: u64 = 32 * MIB;
const END: u32 = u32::MAX;

fn checksum(data: &[u8], offset: usize, crc: &Crc) -> io::Result<()> {
    match (word(data, offset)?, word(data, offset + 4)?) {
        (0, 0) => Ok(()),
        (2, 32) => check(word(data, offset + 8)? == crc.sum()),
        _ => Err(bad()),
    }
}

pub(super) fn unpack(file: &File, out: &mut File, guard: &Guard) -> io::Result<()> {
    let end = file.metadata()?.len().checked_sub(512).ok_or_else(bad)?;
    let trailer = read(file, end, 512, 512)?;
    let k = &trailer;
    check(
        k.starts_with(b"koly")
            && word(k, 4)? == 4
            && word(k, 8)? == 512
            && long(k, 16)? == 0
            && long(k, 24)? == 0
            && word(k, 60)? == 1,
    )?;
    let size = long(k, 32)?;
    let sectors = long(k, 492)?;
    let offset = long(k, 216)?;
    let len = long(k, 224)?;
    check(
        size <= 1024 * MIB
            && (1..=2048 * MIB / 512).contains(&sectors)
            && offset >= size
            && offset.checked_add(len).is_some_and(|n| n <= end),
    )?;
    let plist = decode::dictionary(&read(file, offset, len, 4 * MIB)?).map_err(|_| bad())?;
    let blocks = plist
        .get("resource-fork")
        .and_then(Value::as_dictionary)
        .and_then(|r| r.get("blkx"))
        .and_then(Value::as_array)
        .ok_or_else(bad)?;
    let [block] = blocks.as_slice() else {
        return Err(io::Error::other("expected one whole-disk UDIF partition"));
    };
    let table = block
        .as_dictionary()
        .and_then(|r| r.get("Data"))
        .and_then(Value::as_data)
        .ok_or_else(bad)?;
    check(
        table.starts_with(b"mish")
            && word(table, 4)? == 1
            && long(table, 8)? == 0
            && long(table, 16)? == sectors
            && long(table, 24)? == 0,
    )?;
    let count = word(table, 200)?;
    check((2..=65536).contains(&count) && table.len() as u64 == 204 + 40 * u64::from(count))?;
    let mut disk = Disk::default();
    for run in table.get(204..).ok_or_else(bad)?.as_chunks::<40>().0 {
        guard.check()?;
        disk.append(file, out, run, sectors, size, guard)?;
    }
    check(disk.ended && disk.sector == sectors && disk.offset == size)?;
    checksum(k, 80, &disk.packed)?;
    checksum(table, 64, &disk.unpacked)?;
    let mut master = Crc::new();
    master.update(bytes(table, 72, 4)?);
    checksum(k, 352, &master)
}

#[derive(Default)]
struct Disk {
    sector: u64,
    offset: u64,
    packed: Crc,
    unpacked: Crc,
    ended: bool,
}
impl Disk {
    fn append(
        &mut self,
        file: &File,
        out: &mut File,
        run: &[u8],
        sectors: u64,
        size: u64,
        guard: &Guard,
    ) -> io::Result<()> {
        let kind = word(run, 0)?;
        let count = long(run, 16)?;
        let packed = long(run, 32)?;
        check(
            !self.ended
                && long(run, 8)? == self.sector
                && count <= sectors - self.sector
                && packed <= size - self.offset,
        )?;
        if kind == END {
            self.ended = true;
            return check(count == 0 && packed == 0);
        }
        check(count > 0)?;
        self.sector += count;
        let len = count * 512;
        if matches!(kind, 0 | 2) {
            check(packed == 0)?;
            return self.zeros(out, len, kind == 0, guard);
        }
        check(len <= RUN)?;
        let data = match kind {
            1 | 0x8000_0005 => {
                check(long(run, 24)? == self.offset)?;
                let input = read(file, self.offset, packed, RUN)?;
                self.offset += packed;
                self.packed.update(&input);
                if kind == 1 {
                    check(len == packed)?;
                    input
                } else {
                    inflate(&input, len, RUN)?
                }
            }
            _ => return Err(io::Error::other("unsupported UDIF compression")),
        };
        self.unpacked.update(&data);
        out.write_all(&data)
    }

    /// Empty areas take no space in the image, so one run can cover most of the volume.
    /// Ignored runs contribute nothing to the partition checksum.
    fn zeros(&mut self, out: &mut File, len: u64, counted: bool, guard: &Guard) -> io::Result<()> {
        let zeros = vec![0; usize::try_from(len.min(MIB)).map_err(|_| bad())?];
        let mut left = len;
        while left > 0 {
            guard.check()?;
            let n = usize::try_from(left.min(MIB)).map_err(|_| bad())?;
            let part = zeros.get(..n).ok_or_else(bad)?;
            if counted {
                self.unpacked.update(part);
            }
            out.write_all(part)?;
            left -= n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_empty_run_can_exceed_the_limit_for_packed_runs() {
        let sectors = RUN / 512 + 3;
        let active = std::sync::Arc::new(());
        let guard = Guard::new(std::sync::Arc::downgrade(&active), None);
        let cancelled = Guard::new(std::sync::Weak::new(), None);
        for kind in [0_u32, 2] {
            let mut run = [0; 40];
            run[..4].copy_from_slice(&kind.to_be_bytes());
            run[16..24].copy_from_slice(&sectors.to_be_bytes());
            let file = tempfile::tempfile().unwrap();
            let mut out = tempfile::tempfile().unwrap();
            let mut disk = Disk::default();
            disk.append(&file, &mut out, &run, sectors, 0, &guard)
                .unwrap();
            assert_eq!(out.metadata().unwrap().len(), sectors * 512);
            assert_eq!(disk.unpacked.sum() != 0, kind == 0);
            let mut out = tempfile::tempfile().unwrap();
            assert!(
                Disk::default()
                    .append(&file, &mut out, &run, sectors, 0, &cancelled)
                    .is_err()
            );
            assert_eq!(out.metadata().unwrap().len(), 0);
            assert!(
                Disk::default()
                    .append(&file, &mut out, &run, sectors - 1, 0, &guard)
                    .is_err()
            );
        }
    }
}
