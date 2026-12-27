//! Apple block framing, as seen in go-ios `dtx_codec/lz4decompress.go`.
//! Keep a shared history for references crossing block boundaries.
use super::{MAX, Result, bad, length, take};

pub(super) fn expand(mut input: &[u8]) -> Result<Vec<u8>> {
    let total = length(&mut input)?;
    if total == 0 || total > MAX {
        return Err(bad());
    }
    let mut out = Vec::new();
    for _ in 0..4096 {
        if input.is_empty() || input == b"bv4$" {
            break;
        }
        let tag = take(&mut input, 4)?;
        let size = length(&mut input)?;
        let limit = out
            .len()
            .checked_add(size)
            .filter(|n| *n <= total)
            .ok_or_else(bad)?;
        match tag {
            b"bv4-" => out.extend_from_slice(take(&mut input, size)?),
            b"bv41" => {
                let compressed = length(&mut input)?;
                block(take(&mut input, compressed)?, &mut out, limit)?;
            }
            _ => return Err(bad()),
        }
        if out.len() != limit {
            return Err(bad());
        }
    }
    if out.len() != total || !(input.is_empty() || input == b"bv4$") {
        return Err(bad());
    }
    Ok(out)
}
fn count(input: &mut &[u8], nibble: u8) -> Result<usize> {
    let mut n = usize::from(nibble);
    if n == 15 {
        loop {
            let [v] = super::array(input)?;
            n = n.checked_add(usize::from(v)).ok_or_else(bad)?;
            if v < 255 {
                break;
            }
        }
    }
    Ok(n)
}
fn block(mut input: &[u8], out: &mut Vec<u8>, limit: usize) -> Result<()> {
    while !input.is_empty() {
        let [token]: [u8; 1] = super::array(&mut input)?;
        let literals = count(&mut input, token >> 4)?;
        if literals > limit.saturating_sub(out.len()) {
            return Err(bad());
        }
        out.extend_from_slice(take(&mut input, literals)?);
        if input.is_empty() {
            break;
        }
        let distance = usize::from(u16::from_le_bytes(super::array(&mut input)?));
        let n = count(&mut input, token & 15)?
            .checked_add(4)
            .ok_or_else(bad)?;
        if distance == 0 || n > limit.saturating_sub(out.len()) {
            return Err(bad());
        }
        for _ in 0..n {
            let index = out.len().checked_sub(distance).ok_or_else(bad)?;
            out.push(*out.get(index).ok_or_else(bad)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlapping_match_and_literal_tail() {
        let mut wire = 12u32.to_le_bytes().to_vec();
        wire.extend(b"bv41");
        wire.extend(12u32.to_le_bytes());
        wire.extend(10u32.to_le_bytes());
        wire.extend(b"\x12a\x01\0\x50hello");
        wire.extend(b"bv4$");
        assert_eq!(expand(&wire).unwrap(), b"aaaaaaahello");
        wire[18] = 0;
        assert!(expand(&wire).is_err());
        assert!(expand(&u32::MAX.to_le_bytes()).is_err());
    }
}
