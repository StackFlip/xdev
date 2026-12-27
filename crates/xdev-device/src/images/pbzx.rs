//! Sequential PBZX blocks contain one unaligned odc cpio stream. See saagarjha/unxip.
//! The decoder receives one bounded XZ stream at a time, even across cpio headers.

use std::io::{self, Cursor, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use super::{Result, archive::failed};

const BLOCK: u64 = 32 * 1024 * 1024;
const TOTAL: u64 = 64 * 1024 * 1024 * 1024;
const MEMBER: u64 = 1024 * 1024 * 1024;

struct Blocks<'a, D> {
    stream: &'a mut dyn Read,
    block: Cursor<Vec<u8>>,
    decode: D,
    size: u64,
    left: u64,
    count: u32,
}

fn number(input: &mut dyn Read) -> io::Result<u64> {
    let mut data = [0; 8];
    input.read_exact(&mut data)?;
    Ok(u64::from_be_bytes(data))
}

fn bad() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl<D: Fn(&[u8], u64) -> Result<Vec<u8>>> Read for Blocks<'_, D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.block.position() == self.block.get_ref().len() as u64 {
            self.count = self.count.checked_sub(1).ok_or_else(bad)?;
            let raw = number(self.stream)?;
            let packed = number(self.stream)?;
            if !(1..=self.size).contains(&raw) || !(1..=BLOCK).contains(&packed) {
                return Err(bad());
            }
            self.left = self.left.checked_sub(raw).ok_or_else(bad)?;
            let mut data = vec![0; usize::try_from(packed).map_err(|_| bad())?];
            self.stream.read_exact(&mut data)?;
            if packed != self.size && data.starts_with(b"\xfd7zXZ\0") {
                data = (self.decode)(&data, raw).map_err(|_| bad())?;
            }
            if u64::try_from(data.len()) != Ok(raw) {
                return Err(bad());
            }
            self.block = Cursor::new(data);
        }
        self.block.read(buf)
    }
}

pub(super) fn extract(
    input: &mut dyn Read,
    suffix: &str,
    out: &mut dyn Write,
    decode: impl Fn(&[u8], u64) -> Result<Vec<u8>>,
) -> Result<()> {
    let mut magic = [0; 4];
    input.read_exact(&mut magic).map_err(|_| failed())?;
    let size = number(input).map_err(|_| failed())?;
    if &magic != b"pbzx" || !(1..=BLOCK).contains(&size) {
        return Err(failed());
    }
    let mut reader = Blocks {
        stream: input,
        block: Cursor::default(),
        decode,
        size,
        left: TOTAL,
        count: 8192,
    };
    cpio(&mut reader, suffix, out).map_err(|_| failed())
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
        if name.pop() != Some(0) {
            return Err(bad());
        }
        if name == b"TRAILER!!!" {
            return Err(bad());
        }
        let path = Path::new(std::ffi::OsStr::from_bytes(&name));
        let selected = path.ends_with(suffix);
        let mut file = reader.take(size);
        if selected {
            if mode & 0o170_000 != 0o100_000
                || !(1..=MEMBER).contains(&size)
                || path.components().any(|c| {
                    !matches!(
                        c,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                })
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
        let mut input = synthetic("./Xcode.app/Contents/support.pkg", b"target");
        input.extend([9; 1024]);
        let mut stream = input.as_slice();
        let mut result = Vec::new();
        extract(&mut stream, "Contents/support.pkg", &mut result, |_, _| {
            Err(failed())
        })
        .unwrap();
        assert_eq!(result, b"target");
        assert_eq!(stream.len(), 1024);
        for name in ["../Contents/support.pkg", "other"] {
            let mut input = synthetic(name, b"x");
            assert!(
                extract(
                    &mut input.as_slice(),
                    "Contents/support.pkg",
                    &mut Vec::new(),
                    |_, _| Err(failed())
                )
                .is_err()
            );
            input[20..28].copy_from_slice(&u64::MAX.to_be_bytes());
            assert!(
                extract(
                    &mut input.as_slice(),
                    "Contents/support.pkg",
                    &mut Vec::new(),
                    |_, _| Err(failed())
                )
                .is_err()
            );
        }
    }
}
