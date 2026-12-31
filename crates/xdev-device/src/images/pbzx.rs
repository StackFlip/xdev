//! PBZX blocks contain one unaligned odc cpio stream. See saagarjha/unxip.
//! Only four blocks can be in flight. Join in input order even when raw blocks
//! are ready first. A short final block ends read-ahead.

use std::collections::VecDeque;
use std::io::{self, Cursor, Read, Write};
use std::thread::{self, Scope, ScopedJoinHandle};

use super::{archive::Guard, xz};

const BLOCK: u64 = 32 * 1024 * 1024;
const TOTAL: u64 = 64 * 1024 * 1024 * 1024;
const MEMBER: u64 = 1024 * 1024 * 1024;

enum Pending<'a> {
    Ready(Vec<u8>),
    Failed(io::Error),
    Worker(ScopedJoinHandle<'a, io::Result<Vec<u8>>>),
}
struct Blocks<'a, 'scope, 'env> {
    stream: &'a mut dyn Read,
    block: Cursor<Vec<u8>>,
    scope: &'scope Scope<'scope, 'env>,
    pending: VecDeque<Pending<'scope>>,
    size: u64,
    left: u64,
    count: u32,
    guard: &'a Guard,
}

fn number(input: &mut dyn Read) -> io::Result<u64> {
    let mut data = [0; 8];
    input.read_exact(&mut data)?;
    Ok(u64::from_be_bytes(data))
}

fn bad() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Blocks<'_, '_, '_> {
    fn enqueue(&mut self) -> io::Result<()> {
        self.guard.check()?;
        self.count = self.count.checked_sub(1).ok_or_else(bad)?;
        let raw = number(self.stream)?;
        let packed = number(self.stream)?;
        if !(1..=self.size).contains(&raw) || !(1..=BLOCK).contains(&packed) {
            return Err(bad());
        }
        let before = TOTAL - self.left;
        self.left = self.left.checked_sub(raw).ok_or_else(bad)?;
        if before >> 29 != (TOTAL - self.left) >> 29 {
            self.guard.note(format!(
                "Scanned {} MiB of Xcode files",
                (TOTAL - self.left) >> 20
            ));
        }
        let mut data = vec![0; usize::try_from(packed).map_err(|_| bad())?];
        self.stream.read_exact(&mut data)?;
        if raw < self.size {
            self.count = 0;
        }
        let pending = if raw == packed {
            Pending::Ready(data)
        } else {
            let size = usize::try_from(raw).map_err(|_| bad())?;
            Pending::Worker(thread::Builder::new().spawn_scoped(self.scope, move || {
                let mut output = Vec::with_capacity(size);
                xz::decode(&data, size, &mut output)?;
                Ok(output)
            })?)
        };
        self.pending.push_back(pending);
        Ok(())
    }
}

impl Read for Blocks<'_, '_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.block.position() == self.block.get_ref().len() as u64 {
            self.guard.check()?;
            for _ in self.pending.len()..4 {
                if self.count == 0 || matches!(self.pending.back(), Some(Pending::Ready(_))) {
                    break;
                }
                if let Err(err) = self.enqueue() {
                    // Read-ahead may cross the selected member. Surface the error
                    // only if cpio actually requests this block.
                    self.pending.push_back(Pending::Failed(err));
                    self.count = 0;
                    break;
                }
            }
            self.block = Cursor::new(match self.pending.pop_front().ok_or_else(bad)? {
                Pending::Ready(data) => data,
                Pending::Failed(err) => return Err(err),
                Pending::Worker(handle) => handle.join().map_err(|_| bad())??,
            });
        }
        self.block.read(buf)
    }
}

pub(super) fn extract(
    input: &mut dyn Read,
    suffix: &str,
    out: &mut dyn Write,
    guard: &Guard,
) -> io::Result<()> {
    let mut magic = [0; 4];
    input.read_exact(&mut magic)?;
    let size = number(input)?;
    if &magic != b"pbzx" || !(1..=BLOCK).contains(&size) {
        return Err(bad());
    }
    thread::scope(|scope| {
        let mut reader = Blocks {
            stream: input,
            block: Cursor::default(),
            scope,
            pending: VecDeque::new(),
            size,
            left: TOTAL,
            count: 8192,
            guard,
        };
        cpio(&mut reader, suffix, out)
    })
}
fn octal(field: Option<&[u8]>) -> io::Result<u64> {
    let text = std::str::from_utf8(field.ok_or_else(bad)?).map_err(|_| bad())?;
    u64::from_str_radix(text, 8).map_err(|_| bad())
}

fn cpio(reader: &mut dyn Read, suffix: &str, out: &mut dyn Write) -> io::Result<()> {
    for _ in 0..1_000_000 {
        let mut header = [0; 76];
        reader.read_exact(&mut header)?;
        if !header.starts_with(b"070707") {
            return Err(bad());
        }
        let mode = octal(header.get(18..24))?;
        let len = octal(header.get(59..65))?;
        let size = octal(header.get(65..))?;
        if !(2..=4096).contains(&len) {
            return Err(bad());
        }
        let mut name = vec![0; usize::try_from(len).map_err(|_| bad())?];
        reader.read_exact(&mut name)?;
        if name.pop() != Some(0) || name.contains(&0) {
            return Err(bad());
        }
        if name == b"TRAILER!!!" {
            return Err(bad());
        }
        let path = name.strip_prefix(b"./").unwrap_or(&name);
        let selected = if suffix.starts_with("Contents/") {
            path.iter().position(|b| *b == b'/').is_some_and(|split| {
                let (app, rest) = path.split_at(split);
                app.ends_with(b".app")
                    && app.len() > 4
                    && !app.contains(&b'\\')
                    && rest.strip_prefix(b"/") == Some(suffix.as_bytes())
            })
        } else {
            path == suffix.as_bytes()
        };
        let mut file = reader.take(size);
        if selected {
            if mode & 0o170_000 != 0o100_000
                || !(1..=MEMBER).contains(&size)
                || io::copy(&mut file, out)? != size
            {
                return Err(bad());
            }
            return Ok(());
        }
        if io::copy(&mut file, &mut io::sink())? != size {
            return Err(bad());
        }
    }
    Err(bad())
}

#[cfg(test)]
pub(in crate::images) mod tests {
    use super::*;

    fn entry(name: &str, data: &[u8]) -> Vec<u8> {
        let path_len = name.len() + 1;
        let size = data.len();
        let header = format!("070707{:012}100644{:035}{path_len:06o}{size:011o}", 0, 0);
        assert_eq!(header.len(), 76);
        [header.as_bytes(), name.as_bytes(), &[0], data].concat()
    }

    pub(crate) fn synthetic(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = b"pbzx".to_vec();
        out.extend(32_u64.to_be_bytes());
        let stream = [entry("ignored", b"skip"), entry(name, data)].concat();
        for block in stream.chunks(32) {
            let n = u64::try_from(block.len()).unwrap().to_be_bytes();
            out.extend(n);
            out.extend(n);
            out.extend(block);
        }
        out
    }

    #[test]
    fn scans_across_blocks_and_stops_before_trailing_data() {
        let active = std::sync::Arc::new(());
        let guard = Guard::new(std::sync::Arc::downgrade(&active), None);
        let mut input = synthetic("./Xcode.app/Contents/support.pkg", b"target");
        input.extend([9; 1024]);
        let mut stream = input.as_slice();
        let mut result = Vec::new();
        extract(&mut stream, "Contents/support.pkg", &mut result, &guard).unwrap();
        assert_eq!(result, b"target");
        assert_eq!(stream.len(), 1024);
        for name in ["../Contents/support.pkg", "other"] {
            let mut input = synthetic(name, b"x");
            assert!(
                extract(
                    &mut input.as_slice(),
                    "Contents/support.pkg",
                    &mut Vec::new(),
                    &guard
                )
                .is_err()
            );
            input[20..28].copy_from_slice(&u64::MAX.to_be_bytes());
            assert!(
                extract(
                    &mut input.as_slice(),
                    "Contents/support.pkg",
                    &mut Vec::new(),
                    &guard
                )
                .is_err()
            );
        }
    }

    fn xz_stream(data: &[u8]) -> Vec<u8> {
        let n = u8::try_from(data.len()).unwrap();
        let mut stream = b"\xfd7zXZ\0\0\0\xff\x12\xd9A".to_vec();
        let header = [2, 0, 0x21, 1, 16, 0, 0, 0];
        let mut crc = flate2::Crc::new();
        crc.update(&header);
        stream.extend(header);
        stream.extend(crc.sum().to_le_bytes());
        stream.extend([1, 0, n - 1]);
        stream.extend(data);
        stream.push(0);
        stream.resize(stream.len().next_multiple_of(4), 0);
        let index = [0, 1, n + 16, n];
        crc.reset();
        crc.update(&index);
        stream.extend(index);
        stream.extend(crc.sum().to_le_bytes());
        let footer = [1, 0, 0, 0, 0, 0];
        crc.reset();
        crc.update(&footer);
        stream.extend(crc.sum().to_le_bytes());
        stream.extend(footer);
        stream.extend(b"YZ");
        stream
    }

    #[test]
    fn parallel_xz_and_raw_blocks_preserve_order_and_check_crc() {
        let active = std::sync::Arc::new(());
        let guard = Guard::new(std::sync::Arc::downgrade(&active), None);
        let payload: Vec<_> = (0..=255).collect();
        let mut input = b"pbzx".to_vec();
        input.extend(48_u64.to_be_bytes());
        for (i, part) in entry("sample", &payload).chunks(48).enumerate() {
            let block = if i == 3 {
                part.to_vec()
            } else {
                xz_stream(part)
            };
            input.extend((part.len() as u64).to_be_bytes());
            input.extend((block.len() as u64).to_be_bytes());
            input.extend(block);
        }
        let mut output = Vec::new();
        extract(&mut input.as_slice(), "sample", &mut output, &guard).unwrap();
        assert_eq!(output, payload);
        input[28 + 20] ^= 1;
        assert!(extract(&mut input.as_slice(), "sample", &mut Vec::new(), &guard).is_err());
    }
}
