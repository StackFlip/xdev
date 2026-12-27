//! DTX framing follows idevice's message module. Validate lengths before allocating.
//! Resolve keyed archives with a shared budget for repeated references and cycles.
use crate::debugger::{Socket, disconnected};
use crate::error::{DeviceError, ErrorCode, Result};
use idevice::dvt::message::{Aux, AuxValue, Message, MessageHeader, PayloadHeader};
use plist::{Dictionary, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(super) const CHANNEL: &str = "_requestChannelWithCode:identifier:";
pub(super) fn invalid() -> DeviceError {
    DeviceError::protocol("invalid developer service message")
}
pub(super) fn rejected() -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "the developer service refused the request",
    )
    .with_hint("check the installed development build and run `xdev-device image ensure`")
}

pub(super) fn field<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_dictionary()?.get(k)
}
fn resolve(v: &Value, objects: &[Value], depth: u8, budget: &mut usize) -> Result<Value> {
    let next = depth.checked_sub(1).ok_or_else(invalid)?;
    let size = v
        .as_data()
        .map_or_else(|| v.as_string().map_or(0, str::len), <[u8]>::len);
    *budget = budget
        .checked_sub(size.saturating_add(64))
        .ok_or_else(invalid)?;
    match v {
        Value::Uid(uid) => {
            let index = usize::try_from(uid.get()).map_err(|_| invalid())?;
            resolve(
                objects.get(index).ok_or_else(invalid)?,
                objects,
                next,
                budget,
            )
        }
        Value::Array(arr) => arr
            .iter()
            .map(|x| resolve(x, objects, next, budget))
            .collect::<Result<_>>()
            .map(Value::Array),
        Value::Dictionary(dict) => {
            let mut d = Dictionary::new();
            for (key, val) in dict {
                if key != "$class" {
                    *budget = budget.checked_sub(key.len()).ok_or_else(invalid)?;
                    d.insert(key.clone(), resolve(val, objects, next, budget)?);
                }
            }
            collection(d)
        }
        _ => Ok(v.clone()),
    }
}
fn collection(mut d: Dictionary) -> Result<Value> {
    if let Some(Value::Array(values)) = d.remove("NS.objects") {
        if let Some(Value::Array(keys)) = d.remove("NS.keys") {
            if keys.len() != values.len() {
                return Err(invalid());
            }
            for (key, val) in keys.into_iter().zip(values) {
                d.insert(key.into_string().ok_or_else(invalid)?, val);
            }
        } else {
            return Ok(Value::Array(values));
        }
    }
    Ok(d.remove("NS.data")
        .or_else(|| d.remove("NS.string"))
        .unwrap_or(Value::Dictionary(d)))
}
pub(super) fn archive(data: &[u8], budget: &mut usize) -> Result<Value> {
    let v = Value::from_reader(std::io::Cursor::new(data)).map_err(|_| invalid())?;
    let objects = field(&v, "$objects")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let root = field(&v, "$top")
        .and_then(|v| field(v, "root"))
        .ok_or_else(invalid)?;
    resolve(root, objects, 48, budget)
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (part, remaining) = bytes.split_at_checked(n).ok_or_else(invalid)?;
    *bytes = remaining;
    Ok(part)
}
fn word(bytes: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(
        take(bytes, 4)?.try_into().map_err(|_| invalid())?,
    ))
}
fn arguments(mut bytes: &[u8], budget: &mut usize) -> Result<Vec<Value>> {
    let mut args = Vec::new();
    if bytes.is_empty() {
        return Ok(args);
    }
    if !matches!(word(&mut bytes)?, 0x1f0 | 0xf0) || word(&mut bytes)? != 0 {
        return Err(invalid());
    }
    let size = word(&mut bytes)? as usize;
    if word(&mut bytes)? != 0 || size != bytes.len() {
        return Err(invalid());
    }
    while !bytes.is_empty() {
        if args.len() >= 64 {
            return Err(invalid());
        }
        let kind = word(&mut bytes)?;
        let val = match kind {
            10 => continue,
            1 | 2 => {
                let size = word(&mut bytes)? as usize;
                let raw = take(&mut bytes, size)?;
                if kind == 1 {
                    Value::String(std::str::from_utf8(raw).map_err(|_| invalid())?.into())
                } else {
                    archive(raw, budget)?
                }
            }
            3 | 5 => Value::from(word(&mut bytes)?),
            4 | 6 => Value::from(i64::from_le_bytes(
                take(&mut bytes, 8)?.try_into().map_err(|_| invalid())?,
            )),
            9 => Value::Real(f64::from_le_bytes(
                take(&mut bytes, 8)?.try_into().map_err(|_| invalid())?,
            )),
            _ => return Err(invalid()),
        };
        args.push(val);
    }
    Ok(args)
}
pub(super) struct Frame {
    pub id: u32,
    pub channel: i32,
    pub reply: bool,
    pub wants: bool,
    pub data: Option<Value>,
    pub args: Vec<Value>,
}
impl Frame {
    pub fn selector(&self) -> &str {
        self.data
            .as_ref()
            .and_then(Value::as_string)
            .unwrap_or_default()
    }
}
fn payload(mut bytes: &[u8]) -> Result<(Vec<Value>, Option<Value>)> {
    let kind = word(&mut bytes)? & 255;
    let aux = word(&mut bytes)? as usize;
    let total = word(&mut bytes)? as usize;
    if word(&mut bytes)? != 0 || total != bytes.len() {
        return Err(invalid());
    }
    if kind == 4 {
        return Err(rejected());
    }
    let mut budget = MAX_BYTES * 2;
    let args = arguments(take(&mut bytes, aux)?, &mut budget)?;
    let data = (!bytes.is_empty())
        .then(|| archive(bytes, &mut budget))
        .transpose()?;
    Ok((args, data))
}

struct Parts {
    count: u32,
    next: u32,
    total: usize,
    wants: bool,
    bytes: Vec<u8>,
}
pub(super) struct Peer {
    partial: std::collections::BTreeMap<(u32, u32, i32), Parts>,
    pub io: Socket,
    next: u32,
}
impl Peer {
    pub fn new(io: Socket) -> Self {
        Self {
            io,
            next: 0,
            partial: std::collections::BTreeMap::new(),
        }
    }
    fn begin(&mut self, key: (u32, u32, i32), count: u32, len: usize, wants: bool) -> Result<()> {
        let reserved = self
            .partial
            .values()
            .fold(len, |n, p| n.saturating_add(p.total));
        if reserved > MAX_BYTES || self.partial.len() >= 16 || self.partial.contains_key(&key) {
            return Err(invalid());
        }
        self.partial.insert(
            key,
            Parts {
                count,
                next: u32::from(count > 1),
                total: len,
                wants,
                bytes: Vec::new(),
            },
        );
        Ok(())
    }
    pub async fn read(&mut self) -> Result<Frame> {
        for _ in 0..8192 {
            let mut header = [0; 32];
            self.io
                .read_exact(&mut header)
                .await
                .map_err(disconnected)?;
            let mut h = header.as_slice();
            if word(&mut h)? != 0x1f3d_5b79 || word(&mut h)? != 32 {
                return Err(invalid());
            }
            let fragment = word(&mut h)?;
            let count = fragment >> 16;
            let len = word(&mut h)? as usize;
            let id = word(&mut h)?;
            let conversation = word(&mut h)?;
            let channel = word(&mut h)?.cast_signed();
            let wants = word(&mut h)? & 1 != 0;
            let index = fragment & 0xffff;
            let key = (id, conversation, channel);
            if count > 1024
                || index >= count
                || len > MAX_BYTES
                || conversation > 1
                || (conversation == 1 && wants)
            {
                return Err(invalid());
            }
            // Fragment zero announces the aggregate length without a body.
            // Independent conversations can interleave on the same socket.
            if index == 0 {
                self.begin(key, count, len, wants)?;
                if count > 1 {
                    continue;
                }
            }
            let part = self.partial.get_mut(&key).ok_or_else(invalid)?;
            if (index, count, wants) != (part.next, part.count, part.wants) {
                return Err(invalid());
            }
            let offset = part.bytes.len();
            let end = offset
                .checked_add(len)
                .filter(|n| *n <= part.total)
                .ok_or_else(invalid)?;
            part.bytes.resize(end, 0);
            self.io
                .read_exact(part.bytes.get_mut(offset..).ok_or_else(invalid)?)
                .await
                .map_err(disconnected)?;
            part.next = part.next.saturating_add(1);
            if part.next == count {
                if end != part.total {
                    return Err(invalid());
                }
                let body = self.partial.remove(&key).ok_or_else(invalid)?.bytes;
                self.next = self.next.max(id);
                let (args, data) = payload(&body)?;
                return Ok(Frame {
                    id,
                    channel,
                    reply: conversation != 0,
                    wants,
                    data,
                    args,
                });
            }
        }
        Err(invalid())
    }
    pub async fn send(
        &mut self,
        channel: i32,
        method: &str,
        args: Vec<AuxValue>,
        reply: bool,
    ) -> Result<u32> {
        self.next = self.next.checked_add(1).ok_or_else(invalid)?;
        let header = MessageHeader::new(0, 1, self.next, 0, channel, reply);
        let aux = (!args.is_empty()).then(|| Aux::from_values(args));
        let bytes = Message::new(
            header,
            PayloadHeader::method_invocation(),
            aux,
            Some(method.into()),
        )
        .serialize();
        if bytes.len() > MAX_BYTES {
            return Err(invalid());
        }
        self.io.write_all(&bytes).await.map_err(disconnected)?;
        Ok(self.next)
    }
    pub async fn answer(&mut self, f: &Frame, data: &[u8]) -> Result<()> {
        if f.reply || !f.wants {
            return Ok(());
        }
        let n = u32::try_from(data.len()).map_err(|_| invalid())?;
        let mut header = MessageHeader::new(0, 1, f.id, 1, f.channel, false).serialize();
        header
            .get_mut(12..16)
            .ok_or_else(invalid)?
            .copy_from_slice(&n.checked_add(16).ok_or_else(invalid)?.to_le_bytes());
        for x in [if n == 0 { 0u32 } else { 3 }, 0, n, 0] {
            header.extend(x.to_le_bytes());
        }
        self.io.write_all(&header).await.map_err(disconnected)?;
        self.io.write_all(data).await.map_err(disconnected)
    }
    pub async fn call(
        &mut self,
        channel: i32,
        method: &str,
        args: Vec<AuxValue>,
    ) -> Result<Option<Value>> {
        let id = self.send(channel, method, args, true).await?;
        for _ in 0..128 {
            let f = self.read().await?;
            if !f.reply || f.id != id || f.channel != channel {
                self.answer(&f, &[]).await?;
                continue;
            }
            if f.data.as_ref().and_then(Value::as_boolean) == Some(false) {
                return Err(rejected());
            }
            return Ok(f.data);
        }
        Err(invalid())
    }
    pub async fn open(&mut self, name: &str) -> Result<()> {
        let caps = crate::debugger::dict([
            ("com.apple.private.DTXBlockCompression", 0i64.into()),
            ("com.apple.private.DTXConnection", 1i64.into()),
            (
                "com.apple.instruments.client.processcontrol.capability.terminationCallback",
                1i64.into(),
            ),
        ]);
        self.send(0, "_notifyOfPublishedCapabilities:", vec![arg(caps)], false)
            .await?;
        self.call(0, CHANNEL, vec![AuxValue::U32(1), arg(name)])
            .await?;
        Ok(())
    }
}

pub(super) fn arg(value: impl Into<Value>) -> AuxValue {
    AuxValue::archived_value(value)
}
