//! A small binary plist can reference a large subtree many times. Bound the expanded
//! graph before asking plist to allocate it, including dictionary keys and shared data.
use super::{Result, bad, wire::MAX};

const ITEMS: usize = 65536;

fn take(data: &mut &[u8], width: usize) -> Result<usize> {
    if !matches!(width, 1 | 2 | 4 | 8) {
        return Err(bad());
    }
    let (digits, rest) = data.split_at_checked(width).ok_or_else(bad)?;
    *data = rest;
    digits.iter().try_fold(0_usize, |n, b| {
        n.checked_mul(256)
            .and_then(|v| v.checked_add(usize::from(*b)))
            .ok_or_else(bad)
    })
}
struct Table<'a> {
    data: &'a [u8],
    offsets: &'a [u8],
    width: usize,
    reference: usize,
}
impl<'a> Table<'a> {
    fn object(&self, index: usize) -> Result<(usize, usize, &'a [u8])> {
        let pos = index.checked_mul(self.width).ok_or_else(bad)?;
        let mut offset = self.offsets.get(pos..).ok_or_else(bad)?;
        let start = take(&mut offset, self.width)?;
        let mut data = self.data.get(start..).ok_or_else(bad)?;
        let marker = take(&mut data, 1)?;
        let kind = marker >> 4;
        let mut count = marker & 15;
        if count == 15 && matches!(kind, 4..=6 | 10 | 13) {
            let size = take(&mut data, 1)?;
            if !(16..=19).contains(&size) {
                return Err(bad());
            }
            count = take(&mut data, 1 << (size & 3))?;
        }
        Ok((kind, count, data))
    }
}
pub(super) fn check(bytes: &[u8]) -> Result<()> {
    let (body, trailer) = bytes
        .split_at_checked(bytes.len().checked_sub(32).ok_or_else(bad)?)
        .ok_or_else(bad)?;
    let mut tail = trailer.get(6..).ok_or_else(bad)?;
    let width = take(&mut tail, 1)?;
    let reference = take(&mut tail, 1)?;
    let count = take(&mut tail, 8)?;
    let root = take(&mut tail, 8)?;
    let (data, offsets) = body.split_at_checked(take(&mut tail, 8)?).ok_or_else(bad)?;
    if count > ITEMS || width.saturating_mul(count) != offsets.len() {
        return Err(bad());
    }
    let table = Table {
        data,
        offsets,
        width,
        reference,
    };
    let mut stack = vec![(root, 0_u8)];
    let mut budget = MAX.saturating_mul(2);
    let mut refs = ITEMS;
    while let Some((index, depth)) = stack.pop() {
        if depth > 24 || index >= count {
            return Err(bad());
        }
        let (kind, n, mut children) = table.object(index)?;
        match kind {
            4..=6 => {
                budget = budget
                    .checked_sub(n.saturating_mul(if kind == 6 { 2 } else { 1 }))
                    .ok_or_else(bad)?;
            }
            10 | 13 => {
                let size = if kind == 13 { n.saturating_mul(2) } else { n };
                refs = refs.checked_sub(size).ok_or_else(bad)?;
                for _ in 0..size {
                    stack.push((
                        take(&mut children, table.reference)?,
                        depth.saturating_add(1),
                    ));
                }
            }
            0..=3 | 8 => {}
            _ => return Err(bad()),
        }
    }
    Ok(())
}
