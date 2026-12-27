//! Offline kdebug v2 and `KCData` parsing. Wire facts checked against
//! `pykdebugparser` (`kd_buf_parser`, perf) and the 11.84.0 Core Profile tap.
use super::{BTreeMap, Json, Result, bad, json, trace_summary};
use std::io::Read;

fn uuid() -> Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| bad())?;
    let bits = u128::from_be_bytes(bytes);
    Ok(format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        bits >> 96,
        (bits >> 80) & 65535,
        (bits >> 64) & 4095,
        (bits >> 48) & 4095,
        bits & 0xffff_ffff_ffff
    ))
}
pub(super) fn settings(interval: u32, sampling: bool) -> Result<Json> {
    let mut triggers = Vec::new();
    if sampling {
        triggers.push(json!({"tk":1,"si":1_000_000,"ta":[[1,1,0]],"csd":128,"uuid":uuid()?}));
    }
    let filters = if sampling {
        vec![0x07ff_0000, 0x1fff_0000]
    } else {
        vec![u32::MAX]
    };
    triggers.push(json!({"tk":3,"kdf2":filters,"ta":[[0],[2]],"uuid":uuid()?}));
    Ok(json!({"tc":triggers,"rp":100,"bm":0,"ur":interval}))
}
fn read<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N]> {
    bytes
        .get(offset..)
        .and_then(<[u8]>::first_chunk)
        .copied()
        .ok_or_else(bad)
}
fn word(b: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read(b, offset)?))
}
fn wide(b: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(read(b, offset)?))
}

struct Stack {
    timestamp: u64,
    count: usize,
    frames: Vec<String>,
}
#[derive(Default)]
pub(super) struct Decoder {
    pending: BTreeMap<u64, Stack>,
}
impl Decoder {
    pub(super) fn decode(
        &mut self,
        bytes: &[u8],
        codes: &BTreeMap<u32, String>,
        sampling: bool,
    ) -> Result<Json> {
        let mut events = bytes;
        let mut header = Json::Null;
        match word(bytes, 0)? {
            0x59a2_5807 => return stackshot(bytes),
            0x55aa_0200 => {
                let count = word(bytes, 4)?;
                if count > 200_000 || word(bytes, 20)? & 1 == 0 {
                    return Err(bad());
                }
                let start = 288usize
                    .saturating_add((count as usize).saturating_mul(32))
                    .checked_next_multiple_of(4096)
                    .ok_or_else(bad)?;
                events = bytes.get(start..).ok_or_else(bad)?;
                header = json!({"version":2,"threads":count,"tickFrequencyHz":wide(bytes,24)?,"eventOffset":start});
                self.pending.clear();
            }
            0x55aa_0300 => {
                return Ok(
                    json!({"version":3,"bytes":bytes.len(),"timebaseNumerator":word(bytes,16)?,"timebaseDenominator":word(bytes,20)?}),
                );
            }
            _ => {}
        }
        let mut summary = trace_summary(events, codes);
        let fields = summary.as_object_mut().ok_or_else(bad)?;
        fields.insert("bytes".into(), json!(bytes.len()));
        if !header.is_null() {
            fields.insert("header".into(), header);
        }
        if sampling {
            let mut samples = vec![];
            for record in events.as_chunks::<64>().0 {
                if let Some(name) = codes.get(&(word(record, 48)? & !3)) {
                    self.record(record, name, &mut samples)?;
                }
            }
            fields.insert("samples".into(), Json::Array(samples));
        }
        Ok(summary)
    }
    fn record(&mut self, record: &[u8], name: &str, samples: &mut Vec<Json>) -> Result<()> {
        let tid = wide(record, 40)?;
        match name {
            "PERF_STK_UHdr" => {
                self.pending.remove(&tid);
                let count = usize::try_from(wide(record, 16)?).map_err(|_| bad())?;
                if wide(record, 8)? & 1 == 0 || count == 0 {
                    return Ok(());
                }
                if count > 128 || self.pending.len() >= 4096 {
                    return Err(bad());
                }
                self.pending.insert(
                    tid,
                    Stack {
                        timestamp: wide(record, 0)?,
                        count,
                        frames: Vec::new(),
                    },
                );
            }
            "PERF_STK_UData" => {
                let Some(stack) = self.pending.get_mut(&tid) else {
                    return Ok(());
                };
                for offset in [8, 16, 24, 32] {
                    stack.frames.push(format!("{:#x}", wide(record, offset)?));
                    if stack.frames.len() == stack.count {
                        break;
                    }
                }
                if stack.frames.len() == stack.count {
                    if samples.len() >= 16384 {
                        return Err(bad());
                    }
                    samples.push(json!({"thread":tid,"timestampTicks":stack.timestamp,"addresses":stack.frames}));
                    self.pending.remove(&tid);
                }
            }
            "TRACE_LOST_EVENTS" => self.pending.clear(),
            _ => {}
        }
        Ok(())
    }
}

fn stackshot(mut bytes: &[u8]) -> Result<Json> {
    let size = bytes.len();
    let mut tasks = 0u32;
    let mut threads = 0u32;
    let mut containers = vec![];
    let mut stacks = vec![];
    let mut frames = 0usize;
    for _ in 0..250_000 {
        let kind = word(bytes, 0)?;
        let n = word(bytes, 4)? as usize;
        let flags = wide(bytes, 8)?;
        let (payload, rest) = bytes
            .get(16..)
            .and_then(|b| b.split_at_checked(n))
            .ok_or_else(bad)?;
        bytes = rest;
        match kind {
            0x13 => {
                if containers.len() >= 48 {
                    return Err(bad());
                }
                containers.push(flags);
            }
            0x14 => {
                if containers.pop() != Some(flags) {
                    return Err(bad());
                }
            }
            0x905 => tasks = tasks.saturating_add(1),
            0x906 => threads = threads.saturating_add(1),
            0x11 | 0x20..=0x2f if flags >> 32 == 0x916 => {
                let count = (flags & 0xffff_ffff) as usize;
                frames = frames
                    .checked_add(count)
                    .filter(|v| *v <= 65536)
                    .ok_or_else(bad)?;
                let padding = if kind == 0x11 {
                    0
                } else {
                    (kind & 15) as usize
                };
                if n != count.saturating_mul(8).saturating_add(padding) || stacks.len() >= 16384 {
                    return Err(bad());
                }
                let addresses = payload
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .take(count)
                    .map(|v| wide(v, 0).map(|a| format!("{a:#x}")))
                    .collect::<Result<Vec<_>>>()?;
                stacks.push(json!({"thread":containers.last(),"addresses":addresses}));
            }
            0xf191_58ed if containers.is_empty() => {
                return Ok(
                    json!({"bytes":size,"stackshot":{"tasks":tasks,"threads":threads,"userStacks":stacks}}),
                );
            }
            _ => {}
        }
    }
    Err(bad())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timer_and_kdebug_header_then_split_stack() {
        let mut decoder = Decoder::default();
        let codes = super::super::parse_codes("0x100 PERF_STK_UHdr\n0x104 PERF_STK_UData");
        let mut bytes = vec![0; 4096 + 64];
        bytes[..4].copy_from_slice(&0x55aa_0200u32.to_le_bytes());
        bytes[20] = 1;
        bytes[4104] = 1;
        bytes[4112] = 2;
        bytes[4144..4148].copy_from_slice(&256u32.to_le_bytes());
        let header = decoder.decode(&bytes, &codes, true).unwrap();
        assert_eq!(header["header"]["eventOffset"], 4096);
        let mut data = [0; 64];
        data[8] = 16;
        data[16] = 32;
        data[48..52].copy_from_slice(&260u32.to_le_bytes());
        assert_eq!(
            decoder.decode(&data, &codes, true).unwrap()["samples"][0]["addresses"],
            json!(["0x10", "0x20"])
        );
        assert!(decoder.decode(&bytes[..288], &codes, true).is_err());
    }
    #[test]
    fn bounded_stackshot() {
        let mut bytes = vec![];
        for (kind, size, flags) in [
            (0x59a2_5807u32, 0u32, 0u64),
            (0x13, 0, 44),
            (0x906, 0, 0),
            (0x20, 8, 0x916_0000_0001),
            (0x14, 0, 44),
            (0xf191_58ed, 0, 0),
        ] {
            bytes.extend(kind.to_le_bytes());
            bytes.extend(size.to_le_bytes());
            bytes.extend(flags.to_le_bytes());
            if size == 8 {
                bytes.extend(42u64.to_le_bytes());
            }
        }
        let result = stackshot(&bytes).unwrap();
        assert_eq!(result["stackshot"]["userStacks"][0]["addresses"][0], "0x2a");
        bytes.pop();
        assert!(stackshot(&bytes).is_err());
    }
}
