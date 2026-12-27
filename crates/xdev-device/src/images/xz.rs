//! Adapted from StackFlip `xtoolbox-core apple_archive/xz.rs` (MIT).
//! Single-block XZ with the LZMA2 filter, as used by Xcode PBZX chunks.
//! The whole dictionary lives in the bounded output of one PBZX chunk.

use std::io::{self, Read};
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid XZ block or unsupported LZMA2 settings",
    )
}

fn check(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(invalid()) }
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> io::Result<&'a [u8]> {
    data.split_off(..len).ok_or_else(invalid)
}

fn read<const N: usize>(mut stream: impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn number(data: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_le_bytes(read(data)?))
}

fn byte(data: &mut &[u8]) -> io::Result<u8> {
    let [value] = read(data)?;
    Ok(value)
}

fn crc(data: &[u8]) -> u32 {
    let mut value = u32::MAX;
    for &b in data {
        value ^= u32::from(b);
        for _ in 0..8 {
            value = (value >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(value & 1));
        }
    }
    !value
}

fn integer(data: &mut &[u8]) -> io::Result<u64> {
    let mut value = 0;
    for shift in (0..63).step_by(7) {
        let b = byte(data)?;
        value |= u64::from(b & 127) << shift;
        if b < 128 {
            check(shift == 0 || b != 0)?;
            return Ok(value);
        }
    }
    Err(invalid())
}

fn header(input: &mut &[u8], size: usize) -> io::Result<(usize, Option<u64>)> {
    let length = 4 * (1 + usize::from(*input.first().ok_or_else(invalid)?));
    let bytes = take(input, length - 4)?;
    check(crc(bytes) == number(input)?)?;
    let mut fields = bytes;
    byte(&mut fields)?;
    let flags = byte(&mut fields)?;
    check(flags.is_multiple_of(64))?;
    let packed = if flags & 64 != 0 {
        Some(integer(&mut fields)?)
    } else {
        None
    };
    if flags & 128 != 0 {
        check(integer(&mut fields)? == size as u64)?;
    }
    check(take(&mut fields, 2)? == [0x21, 1] && byte(&mut fields)? <= 40)?;
    check(fields.iter().all(|&v| v == 0))?;
    Ok((length, packed))
}

fn footer(mut input: &[u8], size: usize, unpadded: usize) -> io::Result<()> {
    let index_size = input.len().checked_sub(12).ok_or_else(invalid)?;
    let mut index = take(&mut input, index_size)?;
    let mut fields = take(&mut index, index_size.checked_sub(4).ok_or_else(invalid)?)?;
    check(crc(fields) == number(&mut index)?)?;
    check(take(&mut fields, 2)? == [0, 1])?;
    check(integer(&mut fields)? == unpadded as u64 && integer(&mut fields)? == size as u64)?;
    check(fields.len() < 4 && fields.iter().all(|&b| b == 0))?;
    let checksum = number(&mut input)?;
    check(crc(input.get(..6).ok_or_else(invalid)?) == checksum)?;
    check((u64::from(number(&mut input)?) + 1) * 4 == index_size as u64 && input == b"\0\0YZ")
}

pub(super) fn decode(mut input: &[u8], size: usize, out: &mut Vec<u8>) -> io::Result<()> {
    // Xcode uses check ID zero. XAR covers the packed member.
    check(take(&mut input, 12)? == b"\xfd7zXZ\0\0\0\xff\x12\xd9A")?;
    let (header_len, declared) = header(&mut input, size)?;
    let before = input.len();
    chunks(&mut input, size, out)?;
    let packed = before - input.len();
    check(declared.is_none_or(|n| n == packed as u64))?;
    check(
        take(&mut input, (4 - packed % 4) % 4)?
            .iter()
            .all(|&b| b == 0),
    )?;
    footer(input, size, header_len + packed)
}

fn chunks(input: &mut &[u8], size: usize, out: &mut Vec<u8>) -> io::Result<()> {
    let mut model = None;
    let mut reset = true;
    for _ in 0..65536 {
        let control = byte(input)?;
        if control == 0 {
            return check(out.len() == size);
        }
        let count = 1 + usize::from(u16::from_be_bytes(read(&mut *input)?));
        if control <= 2 {
            check((control == 1) == out.is_empty())?;
            check(count <= size.saturating_sub(out.len()))?;
            out.extend_from_slice(take(input, count)?);
            if control == 1 {
                reset = true;
            }
            continue;
        }
        // Each PBZX chunk starts a fresh dictionary. Mid-block dictionary
        // resets are outside this profile and must never reuse old history.
        check(control >= 128 && (control >= 224) == out.is_empty())?;
        let end = out.len() + count + (usize::from(control & 31) << 16);
        check(end <= size)?;
        let packed = 1 + usize::from(u16::from_be_bytes(read(&mut *input)?));
        if control >= 192 {
            // lc=3, lp=0, pb=2.
            check(byte(input)? == 0x5d)?;
        } else {
            check(model.is_some())?;
        }
        if control >= 160 {
            model = Some(Model::new());
            reset = false;
        }
        check(!reset)?;
        let mut range = Range::new(take(input, packed)?)?;
        let state = model.as_mut().ok_or_else(invalid)?;
        while out.len() < end {
            state.decode(&mut range, out, end)?;
        }
        range.normalize()?;
        check(range.data.is_empty() && range.code == 0)?;
    }
    Err(invalid())
}

struct Range<'a> {
    data: &'a [u8],
    width: u32,
    code: u32,
}

impl<'a> Range<'a> {
    fn new(mut data: &'a [u8]) -> io::Result<Self> {
        check(byte(&mut data)? == 0)?;
        let code = u32::from_be_bytes(read(&mut data)?);
        check(code != u32::MAX)?;
        Ok(Self {
            data,
            width: u32::MAX,
            code,
        })
    }

    fn normalize(&mut self) -> io::Result<()> {
        if self.width < 1 << 24 {
            self.width <<= 8;
            self.code = (self.code << 8) | u32::from(byte(&mut self.data)?);
        }
        Ok(())
    }

    fn bit(&mut self, probs: &mut [u16], index: usize) -> io::Result<usize> {
        let p = probs.get_mut(index).ok_or_else(invalid)?;
        self.normalize()?;
        let split = (self.width >> 11) * u32::from(*p);
        if self.code < split {
            self.width = split;
            *p += (2048 - *p) >> 5;
            Ok(0)
        } else {
            self.width -= split;
            self.code -= split;
            *p -= *p >> 5;
            Ok(1)
        }
    }

    fn tree(
        &mut self,
        probs: &mut [u16],
        base: usize,
        width: usize,
        reverse: bool,
    ) -> io::Result<usize> {
        let mut node = 1;
        let mut value = 0;
        for shift in 0..width {
            let bit = self.bit(probs, base + node)?;
            node = 2 * node + bit;
            value |= bit << shift;
        }
        Ok(if reverse { value } else { node - (1 << width) })
    }

    fn length(&mut self, probs: &mut [u16], pos: usize) -> io::Result<usize> {
        if self.bit(probs, 0)? == 0 {
            return Ok(2 + self.tree(probs, 2 + pos * 8, 3, false)?);
        }
        if self.bit(probs, 1)? == 0 {
            return Ok(10 + self.tree(probs, 34 + pos * 8, 3, false)?);
        }
        Ok(18 + self.tree(probs, 66, 8, false)?)
    }

    fn distance(&mut self, probs: &mut [u16], len: usize) -> io::Result<usize> {
        let slot = self.tree(probs, (len - 2).min(3) * 64, 6, false)?;
        if slot < 4 {
            return Ok(slot + 1);
        }
        let width = slot / 2 - 1;
        let mut value = (2 + (slot & 1)) << width;
        if slot < 14 {
            value += self.tree(probs, 256 + value - slot, width, true)?;
        } else {
            for shift in (4..width).rev() {
                self.normalize()?;
                self.width >>= 1;
                if self.code >= self.width {
                    self.code -= self.width;
                    value |= 1 << shift;
                }
            }
            value += self.tree(probs, 384, 4, true)?;
        }
        value.checked_add(1).ok_or_else(invalid)
    }
}

// Probability trees for 12 LZMA states and four position states. Choices
// partition into match[48], rep[12], G0/G1/G2[12 each] and short rep[48].
struct Model {
    state: usize,
    distances: [usize; 4],
    choices: [u16; 144],
    lengths: [[u16; 322]; 2],
    offsets: [u16; 400],
    literals: Vec<u16>,
}

impl Model {
    fn new() -> Self {
        Self {
            state: 0,
            distances: [1; 4],
            choices: [1024; 144],
            lengths: [[1024; 322]; 2],
            offsets: [1024; 400],
            literals: vec![1024; 768 * 8],
        }
    }

    fn literal(&mut self, r: &mut Range<'_>, out: &mut Vec<u8>) -> io::Result<()> {
        let context = usize::from(out.last().copied().unwrap_or(0) >> 5) * 768;
        let mut matched = self.state >= 7;
        let mut predictor = if matched {
            reference(out, *self.distances.first().ok_or_else(invalid)?)?
        } else {
            0
        };
        let mut symbol = 1;
        for _ in 0..8 {
            let guess = usize::from(predictor >> 7);
            predictor <<= 1;
            let offset = if matched { 256 * (1 + guess) } else { 0 };
            let bit = r.bit(&mut self.literals, context + offset + symbol)?;
            matched &= bit == guess;
            symbol = symbol * 2 + bit;
        }
        out.push(u8::try_from(symbol - 256).map_err(|_| invalid())?);
        self.state = match self.state {
            0..=3 => 0,
            4..=9 => self.state - 3,
            _ => self.state - 6,
        };
        Ok(())
    }

    fn repeated(&mut self, r: &mut Range<'_>, pos: usize) -> io::Result<usize> {
        let state = self.state;
        if r.bit(&mut self.choices, 60 + state)? == 0 {
            if r.bit(&mut self.choices, 96 + 4 * state + pos)? == 0 {
                self.state = if state < 7 { 9 } else { 11 };
                return Ok(1);
            }
        } else {
            let index = if r.bit(&mut self.choices, 72 + state)? == 0 {
                1
            } else {
                2 + r.bit(&mut self.choices, 84 + state)?
            };
            self.distances
                .get_mut(..=index)
                .ok_or_else(invalid)?
                .rotate_right(1);
        }
        self.state = if state < 7 { 8 } else { 11 };
        r.length(self.lengths.last_mut().ok_or_else(invalid)?, pos)
    }

    fn decode(&mut self, r: &mut Range<'_>, out: &mut Vec<u8>, end: usize) -> io::Result<()> {
        let pos = out.len() % 4;
        if r.bit(&mut self.choices, self.state * 4 + pos)? == 0 {
            return self.literal(r, out);
        }
        let len = if r.bit(&mut self.choices, 48 + self.state)? == 0 {
            self.state = if self.state < 7 { 7 } else { 10 };
            let len = r.length(self.lengths.first_mut().ok_or_else(invalid)?, pos)?;
            self.distances.rotate_right(1);
            *self.distances.first_mut().ok_or_else(invalid)? =
                r.distance(&mut self.offsets, len)?;
            len
        } else {
            self.repeated(r, pos)?
        };
        check(len <= end - out.len())?;
        for _ in 0..len {
            out.push(reference(
                out,
                *self.distances.first().ok_or_else(invalid)?,
            )?);
        }
        Ok(())
    }
}

fn reference(out: &[u8], distance: usize) -> io::Result<u8> {
    out.get(out.len().checked_sub(distance).ok_or_else(invalid)?)
        .copied()
        .ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncompressed_continuation_preserves_literal_probabilities() {
        // The first zero literal trains the high bit in context zero. The
        // second range code encodes 0x80 only with that trained probability.
        let stream = [
            0xe0, 0, 0, 0, 5, 0x5d, 0, 0, 0, 0, 0, 0, 2, 0, 0, 1, 0x80, 0, 0, 0, 5, 0, 0x41, 0xff,
            0xfb, 0xe0, 0, 0,
        ];
        let mut out = Vec::new();
        chunks(&mut stream.as_slice(), 3, &mut out).unwrap();
        assert_eq!(out, [0, 1, 0x80]);
    }

    #[test]
    fn dictionary_reset_requires_new_properties_and_model() {
        let reset = [1, 0, 0, 42];
        let continuation = [0x80, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0];
        let fresh = [0xc0, 0, 0, 0, 5, 0x5d, 0, 0, 0, 0, 0, 0, 0];
        let bad = [reset.as_slice(), &continuation].concat();
        assert!(chunks(&mut bad.as_slice(), 2, &mut Vec::new()).is_err());
        let good = [reset.as_slice(), &fresh].concat();
        let mut out = Vec::new();
        chunks(&mut good.as_slice(), 2, &mut out).unwrap();
        assert_eq!(out, [42, 0]);
    }
}
