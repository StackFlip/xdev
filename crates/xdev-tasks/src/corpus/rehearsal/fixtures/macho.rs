//! Minimal little-endian arm64 executables for bundle verification and symbolication.

use crate::{Result, TaskError};

fn words(out: &mut Vec<u8>, fields: &[u32]) {
    out.extend(fields.iter().flat_map(|word| word.to_le_bytes()));
}

fn size(len: usize) -> Result<u32> {
    u32::try_from(len).map_err(|_| TaskError::new("Mach-O fixture too large"))
}

fn executable(commands: &[u8], count: u32) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    words(
        &mut out,
        &[
            0xfeed_facf,
            0x0100_000c,
            0,
            2,
            count,
            size(commands.len())?,
            0,
            0,
        ],
    );
    out.extend(commands);
    Ok(out)
}

fn path_command(out: &mut Vec<u8>, kind: u32, offset: u32, path: &str) -> Result<()> {
    let length = offset
        .checked_add(size(path.len())?)
        .and_then(|v| v.checked_add(1))
        .and_then(|v| v.checked_next_multiple_of(8))
        .ok_or_else(|| TaskError::new("Mach-O path too long"))?;
    words(out, &[kind, length, offset]);
    if offset == 24 {
        words(out, &[0; 3]);
    }
    out.extend(path.as_bytes());
    out.extend(std::iter::repeat_n(0, 8 - out.len() % 8));
    Ok(())
}

pub(super) fn linked(platform: u32, dylibs: &[&str], rpath: Option<&str>) -> Result<Vec<u8>> {
    let mut commands = Vec::new();
    for path in dylibs {
        path_command(&mut commands, 12, 24, path)?;
    }
    if let Some(path) = rpath {
        path_command(&mut commands, 0x8000_001c, 12, path)?;
    }
    words(&mut commands, &[0x32, 24, platform, 0, 0, 0]);
    executable(
        &commands,
        size(
            dylibs
                .len()
                .saturating_add(1 + usize::from(rpath.is_some())),
        )?,
    )
}

pub(in super::super) fn symbolicated_binary() -> Result<Vec<u8>> {
    const TEXT: &[u8; 16] = b"__TEXT\0\0\0\0\0\0\0\0\0\0";
    const BASE: u64 = 0x1_0000_0000;
    const STRINGS: &[u8] = b"\0_fallback_fn\0";
    const UUID: u128 = 0x1122_3344_5566_7788_9900_aabb_ccdd_eeff;
    let mut commands = Vec::new();
    // LC_SEGMENT_64 and one executable __text section.
    words(&mut commands, &[0x19, 152]);
    commands.extend(TEXT);
    for value in [BASE, 0x10000, 0, 0x1000] {
        commands.extend(value.to_le_bytes());
    }
    words(&mut commands, &[5, 5, 1, 0]);
    commands.extend(b"__text\0\0\0\0\0\0\0\0\0\0");
    commands.extend(TEXT);
    commands.extend(BASE.to_le_bytes());
    commands.extend(0x1000_u64.to_le_bytes());
    words(&mut commands, &[0, 2, 0, 0, 0x8000_0400, 0, 0, 0]);
    words(&mut commands, &[0x1b, 24]);
    commands.extend(UUID.to_be_bytes());
    // LC_SYMTAB points past the header and all commands to one nlist_64.
    let symoff = 32 + size(commands.len())? + 24;
    words(
        &mut commands,
        &[2, 24, symoff, 1, symoff + 16, size(STRINGS.len())?],
    );
    let mut out = executable(&commands, 3)?;
    words(&mut out, &[1, 0x010f]);
    out.extend((BASE + 0x100).to_le_bytes());
    out.extend(STRINGS);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn header(bytes: &[u8], count: u32) -> usize {
        assert_eq!(word(bytes, 0), 0xfeed_facf);
        assert_eq!(word(bytes, 4), 0x0100_000c);
        assert_eq!(word(bytes, 12), 2);
        assert_eq!(word(bytes, 16), count);
        32 + word(bytes, 20) as usize
    }

    #[test]
    fn reads_aligned_paths_and_platform() {
        let binary = linked(2, &["12345678"], Some("xyz")).unwrap();
        assert_eq!(header(&binary, 3), binary.len());
        let mut offset = 32;
        for (kind, name) in [(12, "12345678"), (0x8000_001c, "xyz")] {
            assert_eq!(word(&binary, offset), kind);
            let start = offset + word(&binary, offset + 8) as usize;
            offset += word(&binary, offset + 4) as usize;
            assert_eq!(offset % 8, 0);
            assert_eq!(&binary[start..start + name.len()], name.as_bytes());
            assert!(binary[start + name.len()..offset].iter().all(|b| *b == 0));
        }
        assert_eq!(word(&binary, offset), 0x32);
        assert_eq!(word(&binary, offset + 8), 2);
        assert_eq!(offset + 24, binary.len());
        let framework = linked(2, &[], None).unwrap();
        assert_eq!(header(&framework, 1), 56);
    }

    #[test]
    fn reads_segment_uuid_and_symbol_table() {
        let binary = symbolicated_binary().unwrap();
        let end = header(&binary, 3);
        assert_eq!(word(&binary, 32), 0x19);
        assert_eq!(&binary[40..46], b"__TEXT");
        let uuid = 32 + word(&binary, 36) as usize;
        assert_eq!(word(&binary, uuid), 0x1b);
        assert_eq!(
            &binary[uuid + 8..uuid + 24],
            &0x1122_3344_5566_7788_9900_aabb_ccdd_eeff_u128.to_be_bytes()
        );
        let table = uuid + word(&binary, uuid + 4) as usize;
        assert_eq!(word(&binary, table), 2);
        assert_eq!(word(&binary, table + 8) as usize, end);
        assert_eq!(word(&binary, table + 12), 1);
        let strings = word(&binary, table + 16) as usize;
        assert_eq!(
            &binary[strings + word(&binary, end) as usize..],
            b"_fallback_fn\0"
        );
        assert_eq!(&binary[end + 8..strings], &0x1_0000_0100_u64.to_le_bytes());
    }
}
